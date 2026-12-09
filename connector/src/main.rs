//! Local HTTP daemon behind the "Send to Taskwarrior Hardened" Firefox extension: saves the
//! POSTed tab as a Taskwarrior task (`task +tag... add "<title>" url:<url> project:<project>`),
//! annotated with the optional description.
//!
//! Hardened vs. the original 2022 Python version of shenlebantongying/Taskwarrior-Connector:
//!   1. No shell: `task` gets an argument list, so a crafted page title cannot inject commands.
//!   2. Binds 127.0.0.1 only, never the LAN.
//!   3. POST only, and only from an `Origin: moz-extension://...`: a side-effecting GET, or a
//!      POST from an ordinary web page, would let any open tab add tasks (CSRF).

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, thread};

use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};
use wait_timeout::ChildExt;

const HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 34810;
const TASK_TIMEOUT: Duration = Duration::from_secs(10);
const SYNC_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_PROJECT: &str = "Links";
const MAX_BODY_BYTES: u64 = 1 << 20;

/// An unrecoverable `task` invocation, carrying the HTTP status it should answer with.
#[derive(Debug, PartialEq)]
struct TaskError {
    status: u16,
    error: String,
}

impl TaskError {
    fn new(status: u16, error: impl Into<String>) -> Self {
        Self {
            status,
            error: error.into(),
        }
    }
}

/// Taskwarrior project names the connector accepts: letters, digits, `.` (hierarchy), `-`, `_`.
/// Anything else (spaces, `:`, quotes) is refused rather than passed on to `task`.
fn valid_project(p: &str) -> bool {
    (1..=64).contains(&p.len())
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// The uuid in `task rc.verbose=new-uuid add` output ("Created task <uuid>."), anchored on that
/// line so a hook's own output cannot redirect the annotation.
fn created_uuid(out: &str) -> Option<&str> {
    let uuid = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("Created task "))?
        .trim_end_matches('.');
    let groups: Vec<usize> = uuid.split('-').map(str::len).collect();
    (groups == [8, 4, 4, 4, 12] && uuid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .then_some(uuid)
}

/// Reads a pipe to EOF on its own thread, so a verbose command never blocks on a full pipe.
fn drain(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx
}

/// Runs `<program> <args>` and returns its stdout, mapping every failure to an HTTP error.
/// `timeout` bounds both the process and the collection of its output.
fn run_task(
    program: &str,
    path: &str,
    args: &[String],
    timeout: Duration,
) -> Result<String, TaskError> {
    let mut child = Command::new(program)
        .args(args)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => TaskError::new(
                500,
                "'task' binary not found — is Taskwarrior installed and on PATH?",
            ),
            _ => TaskError::new(500, format!("failed to run 'task': {e}")),
        })?;
    let deadline = Instant::now() + timeout;
    let stdout_rx = drain(child.stdout.take().expect("piped stdout"));
    let stderr_rx = drain(child.stderr.take().expect("piped stderr"));
    let status = match child.wait_timeout(timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(TaskError::new(
                504,
                format!(
                    "'task' timed out after {}s — is it waiting on a sync lock or prompt?",
                    timeout.as_secs()
                ),
            ));
        }
        Err(e) => return Err(TaskError::new(500, format!("failed to run 'task': {e}"))),
    };
    // A hook's background descendant can inherit the pipes and hold them open after `task`
    // exits: stop waiting at the deadline (plus a short grace) and keep what was read.
    // ponytail: output is then empty, so a `count` reads as 0; a hook that daemonizes without
    // closing stdout is a hook bug, and the request still answers instead of hanging.
    let collect = |rx: &mpsc::Receiver<String>| {
        let left = deadline.saturating_duration_since(Instant::now());
        rx.recv_timeout(left.max(Duration::from_millis(200)))
            .unwrap_or_default()
    };
    let stdout = collect(&stdout_rx);
    let stderr = collect(&stderr_rx);
    if !status.success() {
        let stderr = stderr.trim();
        return Err(TaskError::new(
            500,
            if stderr.is_empty() {
                "'task' command failed"
            } else {
                stderr
            },
        ));
    }
    Ok(stdout)
}

/// What a request turns into: the HTTP answer, and whether a task was added (triggers a sync).
struct Outcome {
    status: u16,
    body: Value,
    saved: bool,
}

fn outcome(status: u16, body: Value) -> Outcome {
    Outcome {
        status,
        body,
        saved: false,
    }
}

/// Method and Origin checks, done before the body is read (as the Python did): a rejected
/// request never gets to make the single serving thread wait on its body.
fn reject(method: &Method, origin: Option<&str>) -> Option<Outcome> {
    match method {
        Method::Post => {}
        Method::Get => return Some(outcome(404, json!({"error": "use POST"}))),
        _ => return Some(outcome(501, json!({"error": "unsupported method"}))),
    }
    if !origin.is_some_and(|o| o.starts_with("moz-extension://")) {
        return Some(outcome(403, json!({"error": "forbidden origin"})));
    }
    None
}

/// Request logic, independent of the HTTP library so it can be tested with a fake `task`.
fn handle(
    method: &Method,
    origin: Option<&str>,
    body: &[u8],
    task: &dyn Fn(&[String]) -> Result<String, TaskError>,
) -> Outcome {
    if let Some(rejected) = reject(method, origin) {
        return rejected;
    }

    let Ok(body) = std::str::from_utf8(body) else {
        return outcome(400, json!({"error": "missing title/url"}));
    };
    // Like Python's parse_qs: first value per key, blank values dropped.
    let field = |name: &str| {
        form_urlencoded::parse(body.as_bytes())
            .find(|(k, v)| k == name && !v.is_empty())
            .map(|(_, v)| v.into_owned())
    };
    let (Some(title), Some(url)) = (field("title"), field("url")) else {
        return outcome(400, json!({"error": "missing title/url"}));
    };
    let tags = field("tag").unwrap_or_default();
    let project = field("project").unwrap_or_else(|| DEFAULT_PROJECT.into());
    if !valid_project(&project) {
        return outcome(400, json!({"error": "invalid project"}));
    }
    // One line: an annotation is shown on one row by `task list` and read as such by triage.
    let description = field("description")
        .map(|d| d.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|d| !d.is_empty());

    let result: Result<_, TaskError> = (|| {
        // Count completed tasks too: this is a bookmark manager, "Done" means "read", not "gone".
        let existing = task(&[
            format!("url:{url}"),
            "status.not:deleted".into(),
            "count".into(),
        ])?;
        if !matches!(existing.trim(), "" | "0") {
            return Ok(None);
        }
        let mut args: Vec<String> = tags.split_whitespace().map(|t| format!("+{t}")).collect();
        if description.is_some() {
            // Prints the new task's uuid, needed to annotate it.
            args.push("rc.verbose=new-uuid".into());
        }
        args.extend([
            "add".into(),
            title,
            format!("url:{url}"),
            format!("project:{project}"),
        ]);
        let out = task(&args)?;
        let Some(text) = &description else {
            return Ok(Some((out, None)));
        };
        // The task is saved at this point: a failed annotation is a warning, not an error.
        // `--` keeps `project:`, `+tag` or `due:` in the text from being read as modifications.
        let warning = match created_uuid(&out) {
            Some(uuid) => task(&[uuid.into(), "annotate".into(), "--".into(), text.clone()])
                .err()
                .map(|e| format!("description not added: {}", e.error)),
            None => Some("description not added: no task uuid in 'task add' output".into()),
        };
        Ok(Some((out, warning)))
    })();

    match result {
        Ok(None) => outcome(
            200,
            json!({"ok": true, "duplicate": true, "output": "URL already saved"}),
        ),
        Ok(Some((out, warning))) => {
            // `project` and `annotated` tell the extension what was applied (an older connector
            // ignores both fields and sends neither).
            let mut body = json!({
                "ok": true,
                "duplicate": false,
                "output": out.trim(),
                "project": project,
                "annotated": description.is_some() && warning.is_none(),
            });
            if let Some(w) = warning {
                body["warning"] = w.into();
            }
            Outcome {
                status: 200,
                body,
                saved: true,
            }
        }
        Err(e) => outcome(e.status, json!({"error": e.error})),
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("static header")
}

fn respond(mut request: Request, path: &str, task_bin: &str) {
    let origin = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Origin"))
        .map(|h| h.value.as_str().to_owned());
    let run = |args: &[String]| run_task(task_bin, path, args, TASK_TIMEOUT);
    let mut body = Vec::new();
    // ponytail: an allowed client (the extension) that stalls mid-body still blocks this thread;
    // tiny_http exposes no socket read timeout, per-request threads if that ever matters.
    let out = if let Some(rejected) = reject(request.method(), origin.as_deref()) {
        rejected
    } else if request
        .as_reader()
        .take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut body)
        .is_err()
    {
        outcome(400, json!({"error": "unreadable body"}))
    } else if body.len() as u64 > MAX_BODY_BYTES {
        outcome(413, json!({"error": "request body too large"}))
    } else {
        handle(request.method(), origin.as_deref(), &body, &run)
    };

    if out.saved {
        // Best effort: the task is on disk either way, sync only pushes it to other devices sooner.
        let (path, task_bin) = (path.to_owned(), task_bin.to_owned());
        thread::spawn(move || {
            let _ = run_task(&task_bin, &path, &["sync".into()], SYNC_TIMEOUT);
        });
    }

    // HTTP/1.1 with a Content-Length: Firefox's fetch() reported a bare NetworkError on responses
    // whose end was only signaled by the socket closing (MARSTECH-711). tiny_http manages the
    // Connection header itself (keep-alive), so the length is what marks the end.
    let response = Response::from_string(out.body.to_string())
        .with_status_code(out.status)
        .with_header(header("Content-Type", "application/json"));
    let _ = request.respond(response);
}

/// Serves requests one at a time, like the Python HTTPServer it replaces.
fn serve(server: &Server, path: &str, task_bin: &str) {
    for request in server.incoming_requests() {
        respond(request, path, task_bin);
    }
}

/// Homebrew's `task` is not on launchd's default PATH on macOS. On Linux, a systemd user
/// service started before the session imports its environment may lack Linuxbrew and
/// `~/.local/bin` (the usual user-local install) on its PATH.
fn task_path() -> String {
    build_task_path(
        &env::var("PATH").unwrap_or_default(),
        env::var("HOME").ok().as_deref(),
    )
}

fn build_task_path(base: &str, home: Option<&str>) -> String {
    let mut path =
        format!("{base}:/opt/homebrew/bin:/usr/local/bin:/home/linuxbrew/.linuxbrew/bin");
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        path.push_str(&format!(":{home}/.local/bin"));
    }
    path
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let port = match args.as_slice() {
        [_, port] => port.parse().unwrap_or_else(|_| {
            eprintln!("usage: taskwarrior-connector [port]   (default {DEFAULT_PORT})");
            std::process::exit(2);
        }),
        _ => DEFAULT_PORT,
    };
    let server = Server::http((HOST, port)).unwrap_or_else(|e| {
        eprintln!("cannot listen on {HOST}:{port}: {e}");
        std::process::exit(1);
    });
    serve(&server, &task_path(), "task");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::Write;
    use std::net::TcpStream;

    const EXT: Option<&str> = Some("moz-extension://abc");

    /// A fake `task`: answers `count` with `count`, anything else as a successful add.
    fn fake(count: &'static str) -> impl Fn(&[String]) -> Result<String, TaskError> {
        move |args: &[String]| {
            Ok(if args.last().is_some_and(|a| a == "count") {
                count.into()
            } else {
                "Created task 7.".into()
            })
        }
    }

    #[test]
    fn task_path_appends_homebrew_and_user_local_dirs() {
        assert_eq!(
            build_task_path("/usr/bin", Some("/home/u")),
            "/usr/bin:/opt/homebrew/bin:/usr/local/bin:/home/linuxbrew/.linuxbrew/bin:/home/u/.local/bin"
        );
        assert_eq!(
            build_task_path("/usr/bin", None),
            "/usr/bin:/opt/homebrew/bin:/usr/local/bin:/home/linuxbrew/.linuxbrew/bin"
        );
        assert_eq!(
            build_task_path("/usr/bin", Some("")),
            "/usr/bin:/opt/homebrew/bin:/usr/local/bin:/home/linuxbrew/.linuxbrew/bin"
        );
    }

    #[test]
    fn rejects_get_other_methods_and_foreign_origins() {
        let task = fake("0");
        assert_eq!(handle(&Method::Get, EXT, b"", &task).status, 404);
        assert_eq!(handle(&Method::Put, EXT, b"", &task).status, 501);
        assert_eq!(
            handle(&Method::Post, None, b"title=a&url=b", &task).status,
            403
        );
        assert_eq!(
            handle(
                &Method::Post,
                Some("https://evil.example"),
                b"title=a&url=b",
                &task
            )
            .status,
            403
        );
    }

    #[test]
    fn requires_title_and_url() {
        let task = fake("0");
        assert_eq!(handle(&Method::Post, EXT, b"title=a", &task).status, 400);
        assert_eq!(
            handle(&Method::Post, EXT, b"title=&url=b", &task).status,
            400
        );
        assert_eq!(handle(&Method::Post, EXT, b"\xff", &task).status, 400);
    }

    #[test]
    fn adds_task_with_tags_project_and_url() {
        let seen = RefCell::new(Vec::new());
        let task = |args: &[String]| {
            seen.borrow_mut().push(args.to_vec());
            Ok(if args.last().is_some_and(|a| a == "count") {
                "0\n".into()
            } else {
                "Created task 7.\n".into()
            })
        };
        let out = handle(
            &Method::Post,
            EXT,
            b"title=Hi+%22there%22%3B+rm&url=https%3A%2F%2Fx.io%2F%3Fa%3D1&tag=read++rust",
            &task,
        );
        assert_eq!(out.status, 200);
        assert!(out.saved);
        assert_eq!(
            out.body,
            json!({"ok": true, "duplicate": false, "output": "Created task 7.", "project": "Links", "annotated": false})
        );
        let seen = seen.borrow();
        assert_eq!(
            seen[0],
            ["url:https://x.io/?a=1", "status.not:deleted", "count"]
        );
        assert_eq!(
            seen[1],
            [
                "+read",
                "+rust",
                "add",
                "Hi \"there\"; rm",
                "url:https://x.io/?a=1",
                "project:Links"
            ]
        );
    }

    #[test]
    fn uses_chosen_project_and_annotates_description() {
        let seen = RefCell::new(Vec::new());
        let task = |args: &[String]| {
            seen.borrow_mut().push(args.to_vec());
            Ok(match args.last().map(String::as_str) {
                Some("count") => "0\n".into(),
                _ if args.contains(&"add".to_string()) => {
                    "Created task 4be96f7d-4942-49c8-badf-b5660c2984ee.\n".into()
                }
                _ => String::new(),
            })
        };
        let out = handle(
            &Method::Post,
            EXT,
            b"title=a&url=b&project=Lectures.rust&description=see%0A+project%3AX+%2Btag",
            &task,
        );
        assert_eq!(out.status, 200);
        assert!(out.saved);
        assert!(out.body.get("warning").is_none(), "{}", out.body);
        assert_eq!(
            (&out.body["project"], &out.body["annotated"]),
            (&json!("Lectures.rust"), &json!(true))
        );
        let seen = seen.borrow();
        assert_eq!(
            seen[1],
            [
                "rc.verbose=new-uuid",
                "add",
                "a",
                "url:b",
                "project:Lectures.rust"
            ]
        );
        assert_eq!(
            seen[2],
            [
                "4be96f7d-4942-49c8-badf-b5660c2984ee",
                "annotate",
                "--",
                "see project:X +tag"
            ]
        );
    }

    #[test]
    fn created_uuid_reads_only_the_created_line() {
        let uuid = "4be96f7d-4942-49c8-badf-b5660c2984ee";
        let out = format!(
            "------------------------------------\nhook 11111111-2222-3333-4444-555555555555\nCreated task {uuid}.\n"
        );
        assert_eq!(created_uuid(&out), Some(uuid));
        assert_eq!(created_uuid("Created task 7."), None);
        assert_eq!(created_uuid("------------------------------------"), None);
    }

    #[test]
    fn rejects_invalid_projects() {
        let task = fake("0");
        for body in [
            &b"title=a&url=b&project=a+b"[..],
            b"title=a&url=b&project=x%3Ay",
            b"title=a&url=b&project=%22q%22",
        ] {
            let out = handle(&Method::Post, EXT, body, &task);
            assert_eq!(out.status, 400, "{}", String::from_utf8_lossy(body));
            assert!(!out.saved);
        }
    }

    #[test]
    fn failed_annotation_is_a_warning() {
        let task = |args: &[String]| match args.get(1).map(String::as_str) {
            Some("annotate") => Err(TaskError::new(500, "locked")),
            _ if args.last().is_some_and(|a| a == "count") => Ok("0".into()),
            _ => Ok("Created task 4be96f7d-4942-49c8-badf-b5660c2984ee.".into()),
        };
        let out = handle(&Method::Post, EXT, b"title=a&url=b&description=d", &task);
        assert_eq!(out.status, 200);
        assert!(out.saved);
        assert_eq!(out.body["warning"], "description not added: locked");
    }

    #[test]
    fn reports_duplicates_without_adding() {
        let task = fake("2\n");
        let out = handle(&Method::Post, EXT, b"title=a&url=b", &task);
        assert_eq!(out.status, 200);
        assert!(!out.saved);
        assert_eq!(out.body["duplicate"], true);
    }

    #[test]
    fn propagates_task_errors() {
        let task = |_: &[String]| Err(TaskError::new(504, "slow"));
        let out = handle(&Method::Post, EXT, b"title=a&url=b", &task);
        assert_eq!((out.status, out.body), (504, json!({"error": "slow"})));
    }

    fn script(name: &str, body: &str) -> String {
        let dir = env::temp_dir().join(format!("twc-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("task");
        std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        Command::new("chmod").arg("+x").arg(&file).status().unwrap();
        file.to_string_lossy().into_owned()
    }

    #[test]
    fn run_task_maps_process_failures() {
        let path = task_path();
        let none: &[String] = &[];
        assert_eq!(
            run_task("/nonexistent/task", &path, none, TASK_TIMEOUT)
                .unwrap_err()
                .status,
            500
        );
        let failing = script("fail", "echo 'bad filter' >&2; exit 1");
        assert_eq!(
            run_task(&failing, &path, none, TASK_TIMEOUT),
            Err(TaskError::new(500, "bad filter"))
        );
        let slow = script("slow", "sleep 5");
        assert_eq!(
            run_task(&slow, &path, none, Duration::from_millis(200))
                .unwrap_err()
                .status,
            504
        );
        let ok = script("ok", "echo \"$@\"");
        assert_eq!(
            run_task(&ok, &path, &["add".into(), "a b".into()], TASK_TIMEOUT).unwrap(),
            "add a b\n"
        );
        // More than a pipe buffer of output must not block until the timeout.
        let verbose = script("verbose", "head -c 300000 /dev/zero | tr '\\0' x");
        assert_eq!(
            run_task(&verbose, &path, none, TASK_TIMEOUT).unwrap().len(),
            300_000
        );
        // A background descendant holding stdout open must not outlive the deadline.
        let daemonizing = script("daemonizing", "echo saved; sleep 30 &");
        let started = Instant::now();
        assert!(run_task(&daemonizing, &path, none, Duration::from_secs(1)).is_ok());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn http_response_carries_json_and_content_length() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let task_bin = script(
            "http",
            "if [ \"$3\" = count ]; then echo 0; else echo 'Created task 1.'; fi",
        );
        let path = task_path();
        thread::spawn(move || {
            let request = server.recv().unwrap();
            respond(request, &path, &task_bin);
        });
        let body = "title=a&url=b";
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            stream,
            "POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nOrigin: moz-extension://abc\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let lower = response.to_ascii_lowercase();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(lower.contains("content-length: 92"), "{response}");
        assert!(
            lower.contains("content-type: application/json"),
            "{response}"
        );
        assert!(
            response.ends_with(r#"{"annotated":false,"duplicate":false,"ok":true,"output":"Created task 1.","project":"Links"}"#),
            "{response}"
        );
    }
}
