//! E5S12 slice A (WP5a): the daily-driver CLI surface — one-shot input
//! (positional message, `@file`, piped stdin), session flags
//! (`-c/--continue`, `--session`, `--session-id`, `--session-dir`,
//! `--no-session`, `-n/--name`), model/provider flags (`--api-key`,
//! `--thinking`, `--models`, `--list-models`), and the mode auto-selection
//! (non-TTY without an explicit mode ⇒ print mode, upstream
//! cli-integration.md). Hermetic: a fresh agent dir per run; the fake
//! provider (deterministic `echo:` replies) for the session/one-shot
//! tests, a local mock OpenAI endpoint for the api-key/thinking/scope
//! tests (no real provider traffic).

use serde_json::Value;
use std::process::Command;
use std::sync::{Arc, Mutex};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pi-rust")
}

fn home(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pi-rust-e5s12-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Spawn pi-rust with a hermetic agent dir (stdin = null pipe, the
/// default fake provider; provider env cleared).
fn spawn(agent_dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    let home = home("home");
    let mut cmd = Command::new(bin());
    for a in args {
        cmd.arg(a);
    }
    cmd.arg("--agent-dir")
        .arg(agent_dir)
        .env("HOME", &home)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_BASE_URL")
        .env_remove("ANTHROPIC_API_KEY");
    let out = cmd.output().expect("spawning pi-rust");
    let _ = std::fs::remove_dir_all(&home);
    out
}

/// Like `spawn`, but writes `stdin` to the child's stdin (the piped-stdin
/// one-shot form).
fn spawn_stdin(agent_dir: &std::path::Path, args: &[&str], stdin: &str) -> std::process::Output {
    let home = home("home");
    let mut cmd = Command::new(bin());
    for a in args {
        cmd.arg(a);
    }
    cmd.arg("--agent-dir")
        .arg(agent_dir)
        .env("HOME", &home)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_BASE_URL")
        .env_remove("ANTHROPIC_API_KEY")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawning pi-rust");
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("waiting for pi-rust");
    let _ = std::fs::remove_dir_all(&home);
    out
}

fn assert_ok(out: &std::process::Output, what: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{what} failed\n{stderr}");
}

/// The user-message texts of a session file (in entry order).
fn user_texts(path: &std::path::Path) -> Vec<String> {
    message_texts(path, "user")
}

/// The assistant texts of a session file (in entry order).
fn assistant_texts(path: &std::path::Path) -> Vec<String> {
    message_texts(path, "assistant")
}

fn message_texts(path: &std::path::Path, role: &str) -> Vec<String> {
    let raw = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {path:?}: {e}"));
    raw.lines()
        .filter_map(|l| {
            let e: Value = serde_json::from_str(l).ok()?;
            if e.get("type")?.as_str()? != "message" {
                return None;
            }
            let msg = e.get("message")?;
            if msg.get("role")?.as_str()? != role {
                return None;
            }
            msg.get("content")
                .and_then(Value::as_array)
                .map(|c| {
                    c.iter()
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .or_else(|| {
                    msg.get("content")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
        })
        .collect()
}

fn first_line(path: &std::path::Path) -> Value {
    let raw = std::fs::read_to_string(path).unwrap();
    serde_json::from_str(raw.lines().next().unwrap()).unwrap()
}

/// All session files under a dir (recursive).
fn session_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(session_files(&p));
            } else if p.extension().is_some_and(|x| x == "jsonl") {
                out.push(p);
            }
        }
    }
    out
}

// ── One-shot matrix (acceptance 2) ─────────────────────────────────────

#[test]
fn e5s12_one_shot_matrix_same_transcript() {
    let tmp = home("matrix");
    let prompt = "the question";

    // A: positional message.
    let sa = tmp.join("sa.jsonl");
    let out = spawn(
        &tmp.join("a"),
        &["--session-file", sa.to_str().unwrap(), prompt],
    );
    assert_ok(&out, "positional run");

    // B: piped stdin (same input text).
    let sb = tmp.join("sb.jsonl");
    let out = spawn_stdin(
        &tmp.join("b"),
        &["--session-file", sb.to_str().unwrap()],
        prompt,
    );
    assert_ok(&out, "stdin run");

    // C: @file (the file holds exactly the prompt text; no message —
    // upstream: the file text alone is the prompt).
    let ptxt = tmp.join("prompt.txt");
    std::fs::write(&ptxt, prompt).unwrap();
    let sc = tmp.join("sc.jsonl");
    let atxt = format!("@{}", ptxt.display());
    let out = spawn(
        &tmp.join("c"),
        &["--session-file", sc.to_str().unwrap(), &atxt],
    );
    assert_ok(&out, "@file run");

    // D: the reference run for C — the upstream-expanded text as a
    // positional (file text with its trailing newline, no message).
    let wrapped = format!("<file name=\"{}\">\n{prompt}\n</file>\n", ptxt.display());
    let sd = tmp.join("sd.jsonl");
    let out = spawn(
        &tmp.join("d"),
        &["--session-file", sd.to_str().unwrap(), &wrapped],
    );
    assert_ok(&out, "reference run");

    // Same input ⇒ same transcript: positional == stdin, and @file ==
    // its positional reference (the assistant echoes match too).
    assert_eq!(
        user_texts(&sa),
        vec![prompt.to_string()],
        "positional user text"
    );
    assert_eq!(user_texts(&sb), vec![prompt.to_string()], "stdin user text");
    assert_eq!(user_texts(&sc), vec![wrapped.clone()], "@file user text");
    assert_eq!(
        user_texts(&sd),
        vec![wrapped.clone()],
        "reference user text"
    );
    let a = assistant_texts(&sa);
    assert_eq!(
        a,
        vec![format!("echo: {prompt}")],
        "positional assistant text"
    );
    assert_eq!(assistant_texts(&sb), a, "stdin transcript");
    assert_eq!(
        assistant_texts(&sc),
        vec![format!("echo: {wrapped}")],
        "@file transcript"
    );
    assert_eq!(
        assistant_texts(&sd),
        assistant_texts(&sc),
        "reference transcript"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_auto_print_without_p_when_non_tty() {
    // The child's stdin/stdout are pipes (non-TTY): no -p, no --mode —
    // print mode must be selected automatically (acceptance 5).
    let tmp = home("autoprint");
    let out = spawn(&tmp.join("a"), &["hello"]);
    assert_ok(&out, "auto print run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout, "echo: hello\n",
        "stdout = final assistant text only"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Every `*.jsonl` under `dir` (recursive) — session files.
fn jsonl_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "jsonl") {
                out.push(p);
            }
        }
    }
    out
}

#[test]
fn e5s12_no_input_non_tty_is_print_mode_error() {
    // Completeness fix round 1 (WP5a): upstream `resolveAppMode` picks print
    // mode on TTY-ness alone — no input condition (`pi-rust < /dev/null >
    // out`, no args: non-TTY in + non-TTY out must land in print mode's
    // typed error, not fall through to the TUI, which fails on raw mode,
    // exits 0 and leaves a stray session file).
    let tmp = home("non-tty-no-input");
    let agent = tmp.join("a");
    // spawn(): stdout/stderr piped, stdin = null device — both non-TTY.
    let out = spawn(&agent, &[]);

    // (b) print mode's typed error: exit 1, message on stderr, no stdout
    // (the error-exit convention of extension_bridge.rs::wp610_print_mode_error_exit).
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "print-mode error exit\n{stderr}"
    );
    assert!(
        stderr.contains("Text mode requires --prompt"),
        "print-mode typed error\n{stderr}"
    );
    assert!(out.stdout.is_empty(), "no stdout on error");

    // (a) no session file written.
    let sessions = jsonl_files(&agent);
    assert!(sessions.is_empty(), "no session file: {sessions:?}");

    // (c) the TUI never started: its stderr log (corelog::TUI_LOG_FILE,
    // created only in tui_mode, cli.rs) is absent.
    assert!(
        !agent.join("tui-stderr.log").exists(),
        "TUI raw mode must not be touched (tui-stderr.log exists)"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_double_dash_positional() {
    // `--` ends the flag scan: a prompt may begin with `-` (and anything
    // after `--`, flags included, is positional — so --agent-dir goes
    // before it).
    let tmp = home("dashes");
    let sf = tmp.join("s.jsonl");
    let agent = tmp.join("a");
    let home = home("home");
    let out = Command::new(bin())
        .args([
            "--agent-dir",
            agent.to_str().unwrap(),
            "--session-file",
            sf.to_str().unwrap(),
            "--",
            "- leading",
        ])
        .env("HOME", &home)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_BASE_URL")
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .expect("spawning pi-rust");
    let _ = std::fs::remove_dir_all(&home);
    assert_ok(&out, "-- positional run");
    assert_eq!(user_texts(&sf), vec!["- leading".to_string()]);
    let _ = std::fs::remove_dir_all(&tmp);
}

// ── Sessions (acceptance 3) ────────────────────────────────────────────

#[test]
fn e5s12_continue_resumes_most_recent_for_cwd() {
    let tmp = home("continue");
    let agent = tmp.join("agent");
    // Run 1: default layout (the session lands under
    // <agent>/sessions/<encoded-cwd>/).
    let out = spawn(&agent, &["one"]);
    assert_ok(&out, "first run");
    let files = session_files(&agent.join("sessions"));
    assert_eq!(files.len(), 1, "one session file after run 1");
    let file = files[0].clone();
    // Run 2: -c must land the turn in the SAME file.
    let out = spawn(&agent, &["-c", "two"]);
    assert_ok(&out, "-c run");
    let files = session_files(&agent.join("sessions"));
    assert_eq!(files.len(), 1, "-c must not create a second session");
    assert_eq!(files[0], file, "-c must reuse the most recent file");
    assert_eq!(
        user_texts(&file),
        vec!["one".to_string(), "two".to_string()]
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_continue_without_prior_session_creates_one() {
    // Upstream continueRecent: no recent session for the cwd → a new
    // session (not an error).
    let tmp = home("continue-new");
    let out = spawn(&tmp.join("agent"), &["-c", "x"]);
    assert_ok(&out, "-c on empty agent dir");
    let files = session_files(&tmp.join("agent/sessions"));
    assert_eq!(files.len(), 1);
    assert_eq!(user_texts(&files[0]), vec!["x".to_string()]);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_no_session_leaves_no_file() {
    let tmp = home("nosession");
    let agent = tmp.join("agent");
    let out = spawn(&agent, &["--no-session", "hi"]);
    assert_ok(&out, "--no-session run");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("echo: hi"),
        "the run still completes"
    );
    assert!(
        session_files(&agent.join("sessions")).is_empty(),
        "--no-session must not write a session file"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug round 1 (bug 1): RPC `new_session` under `--no-session` must NOT
/// write a session file into the process CWD. The in-memory session
/// carries the `:memory:` sentinel path, whose `parent()` is `""` — the
/// old code computed `dir=""` and created `<ts>_<uuid>.jsonl` in the
/// user's current directory, then switched to it (the reviewer's
/// hand-repro: `--mode rpc --no-session` + `{"type":"new_session"}`).
/// Now: typed error, no file in the CWD or the agent dir.
#[test]
fn e5s12_no_session_new_session_rpc_writes_no_file() {
    use std::io::{BufRead, Write as _};
    let tmp = home("rpc-nosession");
    let cwd = tmp.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let agent = tmp.join("agent");
    let mut child = Command::new(bin())
        .args(["--mode", "rpc", "--no-session"])
        .arg("--agent-dir")
        .arg(&agent)
        .current_dir(&cwd)
        .env("HOME", tmp.join("home"))
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawning pi-rust rpc");
    let req = r#"{"id":"ns1","type":"new_session"}"#;
    writeln!(child.stdin.take().unwrap(), "{req}").expect("sending new_session");
    // Bounded read of stdout until the ns1 response (RPC mode may emit
    // other events first; EOF or the bound ends the loop).
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut resp = None;
    for _ in 0..100 {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => panic!("reading rpc stdout: {e}"),
        }
        if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
            if v.get("id").and_then(Value::as_str) == Some("ns1") && v["type"] == "response" {
                resp = Some(v);
                break;
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let resp = resp.expect("no new_session response on stdout");
    assert_eq!(resp["success"], false, "typed error expected: {resp}");
    assert!(
        resp["error"].as_str().unwrap().contains("in-memory"),
        "{resp}"
    );
    assert!(
        session_files(&cwd).is_empty(),
        "the CWD must not gain a session file: {:?}",
        session_files(&cwd)
    );
    assert!(
        session_files(&agent.join("sessions")).is_empty(),
        "the agent dir must not gain a session file either"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_session_dir_flag_lands_files_there() {
    let tmp = home("sessiondir");
    let agent = tmp.join("agent");
    let sessdir = tmp.join("custom-sess");
    let sd = sessdir.to_str().unwrap();
    let out = spawn(&agent, &["--session-dir", sd, "q"]);
    assert_ok(&out, "--session-dir run");
    let in_custom = session_files(&sessdir);
    assert_eq!(
        in_custom.len(),
        1,
        "the file lands directly in --session-dir"
    );
    assert!(
        session_files(&agent.join("sessions")).is_empty(),
        "no file in the default session dir"
    );
    // And -c finds it again through the same dir (flat layout).
    let out = spawn(&agent, &["--session-dir", sd, "-c", "q2"]);
    assert_ok(&out, "--session-dir -c run");
    assert_eq!(
        user_texts(&in_custom[0]),
        vec!["q".to_string(), "q2".to_string()]
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_session_id_continue_or_create() {
    let tmp = home("sessionid");
    let agent = tmp.join("agent");
    // Create: no existing session with the id → a warning + a new
    // session carrying the id.
    let out = spawn(&agent, &["--session-id", "abc-123", "x"]);
    assert_ok(&out, "--session-id create");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("creating a new session with that id"),
        "expected the create warning\n{stderr}"
    );
    let files = session_files(&agent.join("sessions"));
    assert_eq!(files.len(), 1);
    let hdr = first_line(&files[0]);
    let id = hdr.get("id").and_then(Value::as_str).unwrap();
    assert_eq!(id, "abc-123", "the custom id lands in the header");
    // Continue: the same id now resolves to the existing session.
    let out = spawn(&agent, &["--session-id", "abc-123", "y"]);
    assert_ok(&out, "--session-id continue");
    let files = session_files(&agent.join("sessions"));
    assert_eq!(
        files.len(),
        1,
        "--session-id continue must not create a second file"
    );
    assert_eq!(
        user_texts(&files[0]),
        vec!["x".to_string(), "y".to_string()]
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_session_id_invalid_is_rejected() {
    let tmp = home("sessionid-bad");
    let out = spawn(&tmp.join("agent"), &["--session-id", "-bad", "x"]);
    assert_eq!(out.status.code(), Some(1), "invalid session id must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("session id '-bad' is invalid"), "{stderr}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_session_flag_path_and_partial_id() {
    let tmp = home("session-flag");
    let agent = tmp.join("agent");
    let out = spawn(&agent, &["first"]);
    assert_ok(&out, "first run");
    let file = session_files(&agent.join("sessions")).pop().unwrap();
    let id = first_line(&file)
        .get("id")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    // By file path.
    let path = file.to_str().unwrap();
    let out = spawn(&agent, &["--session", path, "second"]);
    assert_ok(&out, "--session by path");
    assert_eq!(
        user_texts(&file),
        vec!["first".to_string(), "second".to_string()]
    );
    // By partial id (cli.md: full/partial ID).
    let prefix = &id[..6];
    let out = spawn(&agent, &["--session", prefix, "third"]);
    assert_ok(&out, "--session by partial id");
    assert_eq!(
        user_texts(&file),
        vec![
            "first".to_string(),
            "second".to_string(),
            "third".to_string()
        ]
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_name_flag_sets_session_name_at_start() {
    let tmp = home("name");
    let sf = tmp.join("s.jsonl");
    let agent = tmp.join("agent");
    let out = spawn(
        &agent,
        &[
            "--session-file",
            sf.to_str().unwrap(),
            "-n",
            "My Session",
            "n1",
        ],
    );
    assert_ok(&out, "-n run");
    let raw = std::fs::read_to_string(&sf).unwrap();
    let has_name = raw
        .lines()
        .any(|l| l.contains("\"type\":\"session_info\"") && l.contains("\"name\":\"My Session\""));
    assert!(has_name, "the session_info entry carries the name\n{raw}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_name_flag_empty_is_rejected() {
    let tmp = home("name-empty");
    let agent = tmp.join("agent");
    // Bug round 1 (bug 2): the empty/whitespace name must fail BEFORE
    // any session file is created — the old code bailed only after the
    // session block, leaving a header-only stray that the next `-c`
    // resumed (most_recent_for_cwd picks by mtime).
    for name in ["", "  "] {
        let out = spawn(&agent, &["-n", name, "x"]);
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--name requires a non-empty value"),
            "-n {name:?}: {stderr}"
        );
    }
    assert!(
        session_files(&agent.join("sessions")).is_empty(),
        "a failed -n run must not leave a session file behind: {:?}",
        session_files(&agent.join("sessions"))
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

// ── Mock OpenAI endpoint (api-key / thinking / models scope) ───────────

#[derive(Default, Clone)]
struct MockCapture {
    auth: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
}

/// A minimal OpenAI-compatible SSE mock on 127.0.0.1 (the e2e pattern of
/// tests/extension_bridge.rs): records the Authorization header + the
/// request body of every request and answers with one text delta.
struct MockServer {
    base: String,
    captures: Arc<Mutex<Vec<MockCapture>>>,
}

fn find_subsequence(hay: &[u8], needle: &[u8]) -> Option<usize> {
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

impl MockServer {
    fn start() -> (Self, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let captures = Arc::new(Mutex::new(Vec::new()));
        let c = captures.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                use std::io::{Read, Write};
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 65536];
                // Read until the header block + a full body are in.
                loop {
                    let Ok(n) = sock.read(&mut tmp) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        let cl = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() - pos - 4 >= cl {
                            break;
                        }
                    }
                }
                let head_end = find_subsequence(&buf, b"\r\n\r\n")
                    .map(|p| p + 4)
                    .unwrap_or(buf.len());
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
                let auth = head.lines().find_map(|l| {
                    // Lowercase only the header NAME for the match; the
                    // value keeps its case (HTTP token case-insensitivity).
                    let (name, value) = l.split_once(':')?;
                    if name.trim().to_ascii_lowercase() != "authorization" {
                        return None;
                    }
                    Some(value.trim().to_string())
                });
                let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                c.lock().unwrap().push(MockCapture {
                    auth,
                    model: v.get("model").and_then(Value::as_str).map(str::to_string),
                    reasoning_effort: v
                        .get("reasoning_effort")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                });
                let c1 =
                    "{\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"mock ok\"}}]}";
                let c2 = "{\"choices\":[]}";
                let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                let mut resp =
                    String::from("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n");
                for line in sse.split_inclusive('\n') {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let b = line.as_bytes();
                    resp.push_str(&format!("{:x}\r\n", b.len()));
                    resp.push_str(line);
                    resp.push_str("\r\n");
                }
                resp.push_str("0\r\n\r\n");
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });
        (Self { base, captures }, handle)
    }

    /// Run pi-rust against the mock (the openai key is provided via env —
    /// the auth.json / --api-key precedence is what's under test).
    fn run(&self, agent_dir: &std::path::Path, args: &[&str]) -> std::process::Output {
        let home = home("home");
        let mut cmd = Command::new(bin());
        for a in args {
            cmd.arg(a);
        }
        cmd.arg("--agent-dir")
            .arg(agent_dir)
            .env("HOME", &home)
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("PI_CODING_AGENT_SESSION_DIR")
            .env_remove("ANTHROPIC_API_KEY")
            .env("OPENAI_API_KEY", "mock-env-key")
            .env("OPENAI_BASE_URL", &self.base);
        let out = cmd.output().expect("spawning pi-rust");
        let _ = std::fs::remove_dir_all(&home);
        out
    }

    fn captures(&self) -> Vec<MockCapture> {
        self.captures.lock().unwrap().clone()
    }
}

#[test]
fn e5s12_api_key_overrides_for_run_only() {
    let tmp = home("apikey");
    let (mock, _h) = MockServer::start();
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let auth = agent.join("auth.json");
    std::fs::write(
        &auth,
        r#"{"openai":{"type":"api_key","key":"stored-secret"}}"#,
    )
    .unwrap();
    let auth_before = std::fs::read_to_string(&auth).unwrap();

    // auth.json wins without the flag...
    let out = mock.run(
        &agent,
        &["--provider", "openai", "--model", "gpt-5.1", "hi"],
    );
    assert_ok(&out, "stored-key run");
    let caps = mock.captures();
    assert_eq!(
        caps.last().and_then(|c| c.auth.clone()),
        Some("Bearer stored-secret".into())
    );

    // ...the flag key wins with it, for THIS run only...
    let out = mock.run(
        &agent,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-5.1",
            "--api-key",
            "flag-key-123",
            "hi",
        ],
    );
    assert_ok(&out, "flag-key run");
    let caps = mock.captures();
    assert_eq!(
        caps.last().and_then(|c| c.auth.clone()),
        Some("Bearer flag-key-123".into())
    );

    // ...and auth.json is byte-identical after the run.
    assert_eq!(
        std::fs::read_to_string(&auth).unwrap(),
        auth_before,
        "auth.json must be unchanged"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug round 1 (bug 3a): `--api-key ""` used to be accepted — the driver
/// was built with the empty key and failed at runtime with a provider
/// 401 (the reviewer reproduced it against the real endpoint). Now a
/// typed parse error, before any session file or driver exists. The dead
/// base URL keeps even a red run off the real network.
#[test]
fn e5s12_api_key_empty_is_rejected() {
    let tmp = home("apikey-empty");
    let agent = tmp.join("agent");
    let home_dir = tmp.join("home");
    let out = Command::new(bin())
        .args([
            "--provider",
            "openai",
            "--model",
            "gpt-5.1",
            "--api-key",
            "",
            "hi",
        ])
        .arg("--agent-dir")
        .arg(&agent)
        .env("HOME", &home_dir)
        .env("OPENAI_BASE_URL", "http://127.0.0.1:9")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("OPENAI_API_KEY")
        .output()
        .expect("spawning pi-rust");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--api-key requires a non-empty value"),
        "{stderr}"
    );
    assert!(
        session_files(&agent.join("sessions")).is_empty(),
        "the failed run must not create a session file: {:?}",
        session_files(&agent.join("sessions"))
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug round 1 (bug 3b): `--provider fake --model x --api-key k` passed
/// the model guard, but the fake path builds NO driver — the key was
/// silently ignored. Now: a logged warning (the run still completes,
/// like the plugin path's note); documented in docs/cli-reference.md.
#[test]
fn e5s12_api_key_with_fake_provider_warns() {
    let tmp = home("apikey-fake");
    let agent = tmp.join("agent");
    let out = spawn(
        &agent,
        &[
            "--provider",
            "fake",
            "--model",
            "fake-model",
            "--api-key",
            "k",
            "hi",
        ],
    );
    assert_ok(&out, "fake + --api-key run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--api-key is ignored for the fake provider"),
        "{stderr}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("echo: hi"),
        "the fake run still completes"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug round 1 (bug 4): the @file inline cap — a >1 MiB file used to be
/// fully buffered into the prompt string, the session file and the
/// sidecar (multi-GB files OOM the process). Now a typed error, and the
/// runs build BEFORE the session block, so no stray session file.
#[test]
fn e5s12_at_file_over_cap_is_typed_error() {
    let tmp = home("atcap");
    let big = tmp.join("big.txt");
    // 1 MiB + 1 byte (the cap is MAX_INLINE_FILE_BYTES = 1 MiB).
    std::fs::write(&big, vec![b'x'; (1 << 20) + 1]).unwrap();
    let agent = tmp.join("agent");
    let arg = format!("@{}", big.display());
    let out = spawn(&agent, &[arg.as_str(), "hi"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("larger than the 1024 KiB inline cap"),
        "{stderr}"
    );
    assert!(
        session_files(&agent.join("sessions")).is_empty(),
        "the failed run must not create a session file: {:?}",
        session_files(&agent.join("sessions"))
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug round 1 (bug 4): binary @file content used to be inlined as lossy
/// replacement-char garbage (only images were detected). Now a typed
/// error (the NUL-byte heuristic; images are checked first and stay
/// attachments — documented in docs/cli-reference.md).
#[test]
fn e5s12_at_file_binary_is_typed_error() {
    let tmp = home("atbin");
    let blob = tmp.join("blob.bin");
    std::fs::write(&blob, b"\x00\x01\x02\xfePI-RUST\x00tail").unwrap();
    let agent = tmp.join("agent");
    let arg = format!("@{}", blob.display());
    let out = spawn(&agent, &[arg.as_str(), "hi"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("looks like a binary file"), "{stderr}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_thinking_changes_request_field() {
    // openai/gpt-5.1 is a reasoning model in the bundled catalog
    // (thinkingLevelMap high → "high"), so the level lands in the
    // request body as `reasoning_effort` (the openai wire).
    let tmp = home("thinking");
    let (mock, _h) = MockServer::start();
    let agent = tmp.join("agent");
    let out = mock.run(
        &agent,
        &["--provider", "openai", "--model", "gpt-5.1", "hi"],
    );
    assert_ok(&out, "no-thinking run");
    let out = mock.run(
        &agent,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-5.1",
            "--thinking",
            "high",
            "hi",
        ],
    );
    assert_ok(&out, "thinking run");
    let caps = mock.captures();
    assert_eq!(caps.len(), 2, "two requests");
    // openai/gpt-5.1 is a reasoning model with thinkingLevelMap
    // off → "none": without --thinking the default (off) lands as
    // reasoning_effort: "none"; --thinking high overwrites it.
    assert_eq!(
        caps[0].reasoning_effort.as_deref(),
        Some("none"),
        "default (off) wire value without --thinking"
    );
    assert_eq!(
        caps[1].reasoning_effort.as_deref(),
        Some("high"),
        "effort field with --thinking"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_thinking_invalid_level_is_warned_not_fatal() {
    // Upstream args.ts: invalid level → a warning, the run continues
    // (here: with no thinking level at all).
    let tmp = home("thinking-bad");
    let (mock, _h) = MockServer::start();
    let agent = tmp.join("agent");
    let out = mock.run(
        &agent,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-5.1",
            "--thinking",
            "bogus",
            "hi",
        ],
    );
    assert_ok(&out, "invalid thinking level run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid thinking level 'bogus'"),
        "{stderr}"
    );
    let caps = mock.captures();
    // The run continues with the default (off) wire value.
    assert_eq!(
        caps.last().unwrap().reasoning_effort.as_deref(),
        Some("none")
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_models_scope_selects_startup_model() {
    // No --model, no settings default: the scope picks the startup model
    // (the fake default is replaced by the first scoped model).
    let tmp = home("modelscope");
    let (mock, _h) = MockServer::start();
    let agent = tmp.join("agent");
    let out = mock.run(&agent, &["--models", "openai/gpt-5.1", "hi"]);
    assert_ok(&out, "--models run");
    let caps = mock.captures();
    assert_eq!(caps.len(), 1, "the run used the scoped (real) provider");
    assert_eq!(caps[0].model.as_deref(), Some("gpt-5.1"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_models_scope_unknown_pattern_is_typed_error() {
    let tmp = home("modelscope-bad");
    let out = spawn(&tmp.join("agent"), &["--models", "nope/nope", "hi"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no model matches pattern 'nope/nope'"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12_list_models() {
    let tmp = home("listmodels");
    // With a search: the filtered rows.
    let out = spawn(&tmp.join("a"), &["--list-models", "gpt-5.1"]);
    assert_ok(&out, "--list-models with search");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("provider"),
        "the column header first\n{stdout}"
    );
    assert!(
        stdout.contains("gpt-5.1"),
        "the searched model is listed\n{stdout}"
    );
    // Without a search: the full table.
    let out = spawn(&tmp.join("b"), &["--list-models"]);
    assert_ok(&out, "--list-models");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("anthropic") && stdout.contains("openai"),
        "{stdout}"
    );
    // No match: the typed empty line.
    let out = spawn(&tmp.join("c"), &["--list-models", "zzz-no-such-model"]);
    assert_ok(&out, "--list-models no match");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("No models matching"), "{stdout}");
    let _ = std::fs::remove_dir_all(&tmp);
}
