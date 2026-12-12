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
    /// The request's `messages` array (E5S12 slice B: the system prompt
    /// the mock sees — role/content passthrough for the system message).
    messages: Vec<Value>,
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
                    messages: v
                        .get("messages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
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
        self.run_in(agent_dir, &std::env::current_dir().unwrap(), args)
    }

    /// Like [`run`](Self::run), with the child's cwd set (the context-file
    /// discovery and the relative resource paths resolve from it).
    fn run_in(
        &self,
        agent_dir: &std::path::Path,
        cwd: &std::path::Path,
        args: &[&str],
    ) -> std::process::Output {
        let home = home("home");
        let mut cmd = Command::new(bin());
        for a in args {
            cmd.arg(a);
        }
        cmd.arg("--agent-dir")
            .arg(agent_dir)
            .current_dir(cwd)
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

    /// The system message content of the LAST captured request (the mock
    /// answers one run; the system prompt is messages[0]).
    fn last_system_prompt(&self) -> String {
        self.captures()
            .last()
            .and_then(|c| {
                c.messages.iter().find_map(|m| {
                    (m.get("role")?.as_str()? == "system")
                        .then(|| m.get("content")?.as_str().map(str::to_string))?
                })
            })
            .unwrap_or_default()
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

// ── E5S12 slice B (WP5b): resource/tool flags, verbosity, --export,
// auth subcommands. Hermetic like slice A: fresh agent dirs, the fake
// provider for the session-evidence tests, the local mock OpenAI
// endpoint for the system-prompt/context-file evidence.

/// Spawn pi-rust for an `auth ...` subcommand: the agent dir comes from
/// PI_CODING_AGENT_DIR (the auth commands resolve it env-only, like
/// upstream getAgentDir — they take no --agent-dir flag). The provider
/// env is cleared for determinism.
fn auth_spawn(agent_dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(bin());
    for a in args {
        cmd.arg(a);
    }
    cmd.env("PI_CODING_AGENT_DIR", agent_dir)
        .env_remove("GROQ_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("KIMI_API_KEY");
    cmd.output().expect("spawning pi-rust")
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn e5s12b_system_prompt_and_append_flags() {
    let tmp = home("sysprompt");
    let (mock, _h) = MockServer::start();
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // A discovered SYSTEM.md must LOSE against the CLI flag (upstream
    // resource-loader.ts: the CLI source wins over the discovery).
    std::fs::write(agent.join("SYSTEM.md"), "DISCOVERED SYSTEM PROMPT TEXT").unwrap();

    // Baseline: the discovered SYSTEM.md is the prompt.
    let out = mock.run(
        &agent,
        &["--provider", "openai", "--model", "gpt-5.1", "hi"],
    );
    assert_ok(&out, "baseline run");
    let sp = mock.last_system_prompt();
    assert!(
        sp.contains("DISCOVERED SYSTEM PROMPT TEXT"),
        "the discovered SYSTEM.md is the base prompt\n{sp}"
    );

    // --system-prompt (text) replaces it.
    let out = mock.run(
        &agent,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-5.1",
            "--system-prompt",
            "CUSTOM PROMPT TEXT",
            "hi",
        ],
    );
    assert_ok(&out, "--system-prompt run");
    let sp = mock.last_system_prompt();
    assert!(
        sp.starts_with("CUSTOM PROMPT TEXT"),
        "the CLI prompt replaces the discovery\n{sp}"
    );
    assert!(
        !sp.contains("DISCOVERED SYSTEM PROMPT TEXT"),
        "the discovery is gone under the CLI prompt\n{sp}"
    );

    // --system-prompt (file path) reads the file.
    let pf = tmp.join("prompt.txt");
    std::fs::write(&pf, "FILE PROMPT CONTENT").unwrap();
    let out = mock.run(
        &agent,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-5.1",
            "--system-prompt",
            pf.to_str().unwrap(),
            "hi",
        ],
    );
    assert_ok(&out, "--system-prompt file run");
    assert!(
        mock.last_system_prompt().starts_with("FILE PROMPT CONTENT"),
        "the file contents become the prompt"
    );

    // --append-system-prompt adds the addendum section (and replaces the
    // APPEND_SYSTEM.md discovery — the CLI source wins, like SYSTEM.md).
    std::fs::write(agent.join("APPEND_SYSTEM.md"), "DISCOVERED APPEND").unwrap();
    let out = mock.run(
        &agent,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-5.1",
            "--append-system-prompt",
            "EXTRA RULES",
            "hi",
        ],
    );
    assert_ok(&out, "--append-system-prompt run");
    let sp = mock.last_system_prompt();
    assert!(
        sp.contains("<addendum>\nEXTRA RULES\n</addendum>"),
        "the addendum section carries the CLI append\n{sp}"
    );
    assert!(
        !sp.contains("DISCOVERED APPEND"),
        "the CLI append replaces the APPEND_SYSTEM.md discovery\n{sp}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_no_context_files_flag() {
    let tmp = home("nocontext");
    let (mock, _h) = MockServer::start();
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // The cwd carries the context file (the child cwd is set via run_in).
    let cwd = tmp.join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("AGENTS.md"), "CTX-MARKER-XYZ").unwrap();

    // Baseline: the project context section carries the file.
    let out = mock.run_in(
        &agent,
        &cwd,
        &["--provider", "openai", "--model", "gpt-5.1", "hi"],
    );
    assert_ok(&out, "baseline run");
    let sp = mock.last_system_prompt();
    assert!(
        sp.contains("CTX-MARKER-XYZ"),
        "the context file is discovered\n{sp}"
    );

    // -nc: no context-file discovery at all.
    let out = mock.run_in(
        &agent,
        &cwd,
        &["--provider", "openai", "--model", "gpt-5.1", "-nc", "hi"],
    );
    assert_ok(&out, "-nc run");
    let sp = mock.last_system_prompt();
    assert!(
        !sp.contains("CTX-MARKER-XYZ"),
        "-nc skips the context files\n{sp}"
    );
    assert!(
        !sp.contains("project_context"),
        "-nc drops the project_context section\n{sp}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_extension_flags() {
    let tmp = home("extflags");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/shortcut-reg.ts"
    );
    // A clean cwd (no project extensions) for the -e-only case...
    let clean = tmp.join("clean");
    std::fs::create_dir_all(&clean).unwrap();
    // ...and a project cwd carrying a discovered extension.
    let cwd = tmp.join("proj");
    std::fs::create_dir_all(cwd.join(".pi").join("extensions")).unwrap();
    std::fs::write(
        cwd.join(".pi").join("extensions").join("probe.ts"),
        "export default function (pi) { pi.registerCommand('probe', { handler: async () => {} }); }\n",
    )
    .unwrap();

    // -e loads the explicit file (the sidecar's v7 list carries it).
    let out = mock_spawn(agent.join("a1"), &clean, &["-e", fixture, "hi"]);
    assert_ok(&out, "-e run");
    assert!(
        stderr_of(&out).contains("loading extensions (explicit v7 list of 1"),
        "the -e path reaches the sidecar\n{}",
        stderr_of(&out)
    );

    // The project extension is discovered by default (list of 1)...
    let out = mock_spawn(agent.join("a2"), &cwd, &["hi"]);
    assert_ok(&out, "discovery run");
    assert!(
        stderr_of(&out).contains("loading extensions (explicit v7 list of 1"),
        "the project extension is discovered\n{}",
        stderr_of(&out)
    );
    // ...and -ne skips the discovery...
    let out = mock_spawn(agent.join("a3"), &cwd, &["-ne", "hi"]);
    assert_ok(&out, "-ne run");
    let err = stderr_of(&out);
    assert!(
        err.contains("loading extensions (explicit v7 list of 0"),
        "-ne loads no discovered extension\n{err}"
    );
    // ...while an explicit -e still loads under -ne.
    let out = mock_spawn(agent.join("a4"), &cwd, &["-ne", "-e", fixture, "hi"]);
    assert_ok(&out, "-ne -e run");
    assert!(
        stderr_of(&out).contains("loading extensions (explicit v7 list of 1"),
        "-ne keeps the explicit -e path\n{}",
        stderr_of(&out)
    );

    // builtin:<name> is a typed error in v0 (no builtin: loader).
    let out = mock_spawn(agent.join("a5"), &cwd, &["-e", "builtin:mcp", "hi"]);
    assert_eq!(out.status.code(), Some(1), "builtin: must be rejected");
    assert!(
        stderr_of(&out).contains("builtin:mcp is not supported"),
        "{}",
        stderr_of(&out)
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A fake-provider run in `cwd` (the session-evidence runs).
fn mock_spawn(
    agent_dir: std::path::PathBuf,
    cwd: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    let home = home("home");
    let mut cmd = Command::new(bin());
    for a in args {
        cmd.arg(a);
    }
    cmd.arg("--agent-dir")
        .arg(&agent_dir)
        .current_dir(cwd)
        .env("HOME", &home)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY");
    let out = cmd.output().expect("spawning pi-rust");
    let _ = std::fs::remove_dir_all(&home);
    out
}

#[test]
fn e5s12b_no_mcp_flag() {
    let tmp = home("nomcp");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // An invalid entry: the default run logs the parse warning...
    std::fs::write(
        agent.join("mcp.json"),
        r#"{"mcpServers":{"bad":{"type":"stdio"}}}"#,
    )
    .unwrap();
    let cwd = tmp.join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let out = mock_spawn(agent.clone(), &cwd, &["--provider", "fake", "hi"]);
    assert_ok(&out, "mcp warning run");
    assert!(
        stderr_of(&out).contains("mcp server \"bad\""),
        "the configured server is parsed (warning)\n{}",
        stderr_of(&out)
    );

    // ...--no-mcp skips the config entirely (no servers, no tools).
    let out = mock_spawn(
        agent.clone(),
        &cwd,
        &["--provider", "fake", "--no-mcp", "hi"],
    );
    assert_ok(&out, "--no-mcp run");
    let err = stderr_of(&out);
    assert!(
        err.contains("--no-mcp: built-in MCP support disabled"),
        "the typed switch line\n{err}"
    );
    assert!(
        !err.contains("mcp server \"bad\""),
        "the config is not loaded under --no-mcp\n{err}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_skill_flags() {
    let tmp = home("skillflags");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(agent.join("skills")).unwrap();
    std::fs::write(
        agent.join("skills").join("greet.md"),
        "---\nname: greet\ndescription: greets\n---\nGreeting body text\n",
    )
    .unwrap();
    // An explicit-path skill OUTSIDE the discovery dirs.
    let extra = tmp.join("extra-skills");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::write(
        extra.join("extra.md"),
        "---\nname: extra\ndescription: explicit\n---\nExtra body\n",
    )
    .unwrap();
    let cwd = tmp.join("proj");
    std::fs::create_dir_all(&cwd).unwrap();

    // Baseline: /skill:<name> expands (the session records it).
    let out = mock_spawn(
        agent.clone(),
        &cwd,
        &["--provider", "fake", "/skill:greet world"],
    );
    assert_ok(&out, "skill expansion run");
    let files = session_files(&agent.join("sessions"));
    assert_eq!(files.len(), 1, "{files:?}");
    let user = user_texts(&files[0]);
    assert_eq!(user.len(), 1);
    assert!(
        user[0].contains("<skill name=\"greet\"") && user[0].contains("world"),
        "the skill expanded\n{}",
        user[0]
    );

    // -ns: no skills — the /skill: text passes through unchanged.
    let agent2 = tmp.join("agent2");
    std::fs::create_dir_all(agent2.join("skills")).unwrap();
    std::fs::write(
        agent2.join("skills").join("greet.md"),
        "---\nname: greet\ndescription: greets\n---\nGreeting body text\n",
    )
    .unwrap();
    let out = mock_spawn(
        agent2.clone(),
        &cwd,
        &["--provider", "fake", "-ns", "/skill:greet world"],
    );
    assert_ok(&out, "-ns run");
    let files = session_files(&agent2.join("sessions"));
    assert_eq!(files.len(), 1);
    assert_eq!(
        user_texts(&files[0]),
        vec!["/skill:greet world".to_string()],
        "-ns disables the skills"
    );

    // -ns + explicit --skill: the explicit path still loads.
    let out = mock_spawn(
        agent2.clone(),
        &cwd,
        &[
            "--provider",
            "fake",
            "-ns",
            "--skill",
            extra.join("extra.md").to_str().unwrap(),
            "/skill:extra args-here",
        ],
    );
    assert_ok(&out, "-ns --skill run");
    let files = session_files(&agent2.join("sessions"));
    // Two sessions now (the -ns run + this one) — take the newest.
    let mut files = files;
    files.sort_by_key(|p| std::fs::metadata(p).unwrap().modified().unwrap());
    let user = user_texts(files.last().unwrap());
    assert_eq!(user.len(), 1);
    assert!(
        user[0].contains("<skill name=\"extra\"") && user[0].contains("args-here"),
        "the explicit --skill path loads under -ns\n{}",
        user[0]
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_prompt_template_flags() {
    let tmp = home("tplflags");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(agent.join("prompts")).unwrap();
    std::fs::write(agent.join("prompts").join("greet.md"), "template says $1").unwrap();
    // An explicit-path template outside the discovery dirs.
    let extra = tmp.join("extra-prompts");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::write(extra.join("extra.md"), "extra template $1").unwrap();
    let cwd = tmp.join("proj");
    std::fs::create_dir_all(&cwd).unwrap();

    // Baseline: --template resolves from the discovery.
    let out = mock_spawn(
        agent.clone(),
        &cwd,
        &["--provider", "fake", "--template", "greet", "bob"],
    );
    assert_ok(&out, "template run");
    let files = session_files(&agent.join("sessions"));
    assert_eq!(files.len(), 1);
    assert_eq!(user_texts(&files[0]), vec!["template says bob".to_string()]);

    // -np: the discovery is off — the template is unknown.
    let agent2 = tmp.join("agent2");
    std::fs::create_dir_all(agent2.join("prompts")).unwrap();
    std::fs::write(agent2.join("prompts").join("greet.md"), "template says $1").unwrap();
    let out = mock_spawn(
        agent2.clone(),
        &cwd,
        &["--provider", "fake", "-np", "--template", "greet", "bob"],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "-np must reject the discovered template"
    );
    assert!(
        stderr_of(&out).contains("unknown prompt template greet"),
        "{}",
        stderr_of(&out)
    );

    // -np + explicit --prompt-template: the explicit path still loads.
    let out = mock_spawn(
        agent2.clone(),
        &cwd,
        &[
            "--provider",
            "fake",
            "-np",
            "--prompt-template",
            extra.join("extra.md").to_str().unwrap(),
            "--template",
            "extra",
            "zed",
        ],
    );
    assert_ok(&out, "-np --prompt-template run");
    let files = session_files(&agent2.join("sessions"));
    let mut files = files;
    files.sort_by_key(|p| std::fs::metadata(p).unwrap().modified().unwrap());
    assert_eq!(
        user_texts(files.last().unwrap()),
        vec!["extra template zed".to_string()],
        "the explicit template expands under -np"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_theme_flags_typed_behavior() {
    let tmp = home("themeflags");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let cwd = tmp.join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    // A missing --theme path is a warning (the skills pattern).
    let out = mock_spawn(
        agent.clone(),
        &cwd,
        &[
            "--provider",
            "fake",
            "--theme",
            tmp.join("nope.json").to_str().unwrap(),
            "hi",
        ],
    );
    assert_ok(&out, "missing theme run");
    assert!(
        stderr_of(&out).contains("theme: path does not exist"),
        "{}",
        stderr_of(&out)
    );

    // A valid theme file + --use-theme + --no-themes: accepted headless
    // (the theme selection is interactive-only, like upstream — the flag
    // surface parses and the run is unaffected).
    let theme = tmp.join("mytheme.json");
    std::fs::write(&theme, "{}").unwrap();
    let out = mock_spawn(
        agent.clone(),
        &cwd,
        &[
            "--provider",
            "fake",
            "--theme",
            theme.to_str().unwrap(),
            "--use-theme",
            "mytheme",
            "--no-themes",
            "hi",
        ],
    );
    assert_ok(&out, "theme flags run");
    // An unknown --use-theme name is likewise accepted headless (the
    // upstream override applies in interactive mode only).
    let out = mock_spawn(
        agent.clone(),
        &cwd,
        &["--provider", "fake", "--use-theme", "nosuchtheme", "hi"],
    );
    assert_ok(&out, "unknown use-theme run");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_verbose_flag() {
    let tmp = home("verbose");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let cwd = tmp.join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let out = mock_spawn(
        agent.clone(),
        &cwd,
        &["--provider", "fake", "--verbose", "hi"],
    );
    assert_ok(&out, "verbose run");
    let err = stderr_of(&out);
    assert!(
        err.contains("[core] verbose: agent dir"),
        "the startup config goes to the core log\n{err}"
    );
    let out = mock_spawn(agent.clone(), &cwd, &["--provider", "fake", "hi"]);
    assert_ok(&out, "quiet run");
    assert!(
        !stderr_of(&out).contains("[core] verbose:"),
        "no verbose lines without the flag"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_offline_flag() {
    let tmp = home("offline");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // The catalog is the bundled local snapshot (D14 — pi-rust has no
    // startup network): --offline lists it identically, and the PI_OFFLINE
    // env marker behaves the same (upstream main.ts).
    let plain = spawn(&agent, &["--list-models"]);
    assert_ok(&plain, "plain --list-models");
    let offline = spawn(&agent, &["--offline", "--list-models"]);
    assert_ok(&offline, "--offline --list-models");
    assert_eq!(
        stdout_of(&offline),
        stdout_of(&plain),
        "the offline listing is the local snapshot"
    );
    assert!(
        stdout_of(&offline).contains("gpt-5.1") && stdout_of(&offline).contains("anthropic"),
        "the snapshot is listed\n{}",
        stdout_of(&offline)
    );
    let mut cmd = Command::new(bin());
    cmd.arg("--agent-dir")
        .arg(&agent)
        .arg("--list-models")
        .env("PI_OFFLINE", "1")
        .env_remove("HOME");
    let env_run = cmd.output().expect("spawning pi-rust");
    assert_ok(&env_run, "PI_OFFLINE=1 run");
    assert_eq!(
        stdout_of(&env_run),
        stdout_of(&plain),
        "the env marker is equivalent"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_export_flag() {
    let tmp = home("exportflag");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let cwd = tmp.join("run");
    std::fs::create_dir_all(&cwd).unwrap();
    // A session to export.
    let s = cwd.join("s1.jsonl");
    let out = mock_spawn(
        agent.clone(),
        &cwd,
        &[
            "--provider",
            "fake",
            "--session-file",
            s.to_str().unwrap(),
            "hello export",
        ],
    );
    assert_ok(&out, "session run");
    assert!(s.is_file());

    // --export <input>: the derived default name in the cwd, HTML, content
    // matches the session.
    let mut cmd = Command::new(bin());
    let out = cmd
        .arg("--agent-dir")
        .arg(&agent)
        .arg("--export")
        .arg("s1.jsonl")
        .current_dir(&cwd)
        .output()
        .unwrap();
    assert_ok(&out, "--export default name");
    let stdout = stdout_of(&out);
    assert!(
        stdout.starts_with("Exported to: "),
        "the upstream output line\n{stdout}"
    );
    let html_path = cwd.join("pi-rust-session-s1.html");
    assert!(html_path.is_file(), "the derived HTML name: {stdout}");
    let html = std::fs::read_to_string(&html_path).unwrap();
    assert!(html.starts_with("<!DOCTYPE html>"), "the HTML document");
    assert!(html.contains("hello export"), "the session content");

    // --export <input> <output>: the explicit destination.
    let out = Command::new(bin())
        .arg("--agent-dir")
        .arg(&agent)
        .arg("--export")
        .arg("s1.jsonl")
        .arg("out.html")
        .current_dir(&cwd)
        .output()
        .unwrap();
    assert_ok(&out, "--export explicit output");
    assert!(cwd.join("out.html").is_file());
    assert!(stdout_of(&out).contains("out.html"));

    // PRE-run: the export happens before anything else (a --prompt with
    // it is not executed — upstream runs the export right after the
    // version check).
    let out = Command::new(bin())
        .arg("--agent-dir")
        .arg(&agent)
        .arg("--export")
        .arg("s1.jsonl")
        .arg("out2.html")
        .arg("--prompt")
        .arg("never runs")
        .current_dir(&cwd)
        .output()
        .unwrap();
    assert_ok(&out, "--export with --prompt");
    assert!(cwd.join("out2.html").is_file());

    // A missing input is a typed error.
    let out = Command::new(bin())
        .arg("--agent-dir")
        .arg(&agent)
        .arg("--export")
        .arg("nosuch.jsonl")
        .current_dir(&cwd)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr_of(&out).contains("--export"), "{}", stderr_of(&out));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_auth_logout() {
    let tmp = home("authlogout");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let auth = agent.join("auth.json");
    std::fs::write(
        &auth,
        r#"{"groq":{"type":"api_key","key":"gsk-test"},"openai":{"type":"oauth","access":"acc","refresh":"ref","expires":9999999999999}}"#,
    )
    .unwrap();

    // Removing the api-key credential: the message + the other entry stays.
    let out = auth_spawn(&agent, &["auth", "logout", "groq"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(
        stdout_of(&out),
        "Removed stored API key for groq. Environment variables and models.json config are unchanged.\n"
    );
    let data: Value = serde_json::from_str(&std::fs::read_to_string(&auth).unwrap()).unwrap();
    assert!(data.get("groq").is_none(), "the entry is removed");
    assert!(data.get("openai").is_some(), "the other entries stay");

    // Repeating is safe: nothing stored -> 0.
    let out = auth_spawn(&agent, &["auth", "logout", "groq"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        stdout_of(&out),
        "No stored credentials for groq. Environment variables and models.json config are unchanged.\n"
    );

    // An unknown provider: the error + the stored-ids hint, exit 1.
    let out = auth_spawn(&agent, &["auth", "logout", "nosuchprov"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_of(&out);
    assert!(err.contains("Unknown provider \"nosuchprov\"."), "{err}");
    assert!(err.contains("Stored credentials: openai"), "{err}");

    // The oauth credential: the oauth message.
    let out = auth_spawn(&agent, &["auth", "logout", "openai"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_of(&out), "Logged out of openai.\n");

    // Usage: no provider -> exit 1.
    let out = auth_spawn(&agent, &["auth", "logout"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr_of(&out).contains("Usage: pi-rust auth logout <provider>"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_auth_check() {
    let tmp = home("authcheck");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("auth.json"),
        r#"{"groq":{"type":"api_key","key":"gsk-test"},"openai":{"type":"oauth","access":"acc-1","refresh":"ref","expires":9999999999999}}"#,
    )
    .unwrap();

    // ready / exit 0.
    let out = auth_spawn(&agent, &["auth", "check", "--provider", "groq"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_of(&out), "ready\n");
    // --no-refresh: accepted (v0: check never refreshes).
    let out = auth_spawn(
        &agent,
        &["auth", "check", "--provider", "groq", "--no-refresh"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_of(&out), "ready\n");
    // --json: the structured result.
    let out = auth_spawn(&agent, &["auth", "check", "--provider", "groq", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_str(stdout_of(&out).trim()).unwrap();
    assert_eq!(v["status"], "ready");
    assert_eq!(v["provider"], "groq");
    assert_eq!(v["authType"], "api_key");
    // --credentials: the resolved credential.
    let out = auth_spawn(
        &agent,
        &["auth", "check", "--provider", "groq", "--credentials"],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_of(&out), "gsk-test\n");
    // --credentials with an oauth credential: the access token.
    let out = auth_spawn(
        &agent,
        &["auth", "check", "--provider", "openai", "--credentials"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_of(&out), "acc-1\n");

    // not_ready / exit 1 (no credential, no env).
    let out = auth_spawn(&agent, &["auth", "check", "--provider", "anthropic"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout_of(&out), "not_ready\n");
    // --json not_ready carries the reason.
    let out = auth_spawn(
        &agent,
        &["auth", "check", "--provider", "anthropic", "--json"],
    );
    let v: Value = serde_json::from_str(stdout_of(&out).trim()).unwrap();
    assert_eq!(v["status"], "not_ready");
    assert_eq!(v["reason"], "credentials_not_configured");

    // An unknown provider: not_ready/provider_not_found (upstream: the
    // runtime has no such provider).
    let out = auth_spawn(&agent, &["auth", "check", "--provider", "nosuchprov"]);
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_str(
        stdout_of(&auth_spawn(
            &agent,
            &["auth", "check", "--provider", "nosuchprov", "--json"],
        ))
        .trim(),
    )
    .unwrap();
    assert_eq!(v["status"], "not_ready");
    assert_eq!(v["reason"], "provider_not_found");

    // --model resolves the provider through the catalog.
    let out = auth_spawn(&agent, &["auth", "check", "--model", "openai/gpt-5.1"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "openai has the oauth credential here"
    );
    assert_eq!(stdout_of(&out), "ready\n");
    // An unresolvable --model: the upstream INNER-catch path — the invalid
    // result goes to stdout (exit 2), stderr carries no Error line.
    let out = auth_spawn(&agent, &["auth", "check", "--model", "nosuch/model"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "an unknown model is an invalid check result"
    );
    assert_eq!(stdout_of(&out), "invalid\n");
    assert!(!stderr_of(&out).contains("Error"), "{}", stderr_of(&out));
    // --json: exactly the upstream AuthCheckResult keys; the provider is
    // the raw --model string (upstream requestedAuth.provider ?? model).
    let out = auth_spawn(
        &agent,
        &["auth", "check", "--model", "nosuch/model", "--json"],
    );
    assert_eq!(out.status.code(), Some(2));
    let v: Value = serde_json::from_str(stdout_of(&out).trim()).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"status":"invalid","provider":"nosuch/model","reason":"invalid_state"})
    );

    // A malformed auth.json: invalid / exit 2.
    std::fs::write(agent.join("auth.json"), "{broken").unwrap();
    let out = auth_spawn(&agent, &["auth", "check", "--provider", "groq"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stdout_of(&out), "invalid\n");
    // --json invalid output: exactly {status, provider, reason} — no extra
    // "error" key (upstream AuthCheckResult).
    let out = auth_spawn(&agent, &["auth", "check", "--provider", "groq", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let v: Value = serde_json::from_str(stdout_of(&out).trim()).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"status":"invalid","provider":"groq","reason":"invalid_state"})
    );

    // Missing --provider/--model: the typed error (check errors exit 2).
    let out = auth_spawn(&agent, &["auth", "check"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr_of(&out).contains("require --provider"),
        "{}",
        stderr_of(&out)
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_auth_print_credentials() {
    let tmp = home("authprint");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("auth.json"),
        r#"{"groq":{"type":"api_key","key":"gsk-test"},"openai":{"type":"oauth","access":"acc-1","refresh":"ref","expires":9999999999999}}"#,
    )
    .unwrap();

    // print-api-key: the stored key + newline, exit 0 (upstream stdout
    // shape: the value alone).
    let out = auth_spawn(&agent, &["auth", "print-api-key", "--provider", "groq"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_of(&out), "gsk-test\n");

    // The env fallback (no stored credential).
    let mut cmd = Command::new(bin());
    let out = cmd
        .args(["auth", "print-api-key", "--provider", "anthropic"])
        .env("PI_CODING_AGENT_DIR", &agent)
        .env("ANTHROPIC_API_KEY", "env-key-9")
        .env_remove("GROQ_API_KEY")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_of(&out), "env-key-9\n");

    // Nothing configured: the typed error, exit 1.
    let out = auth_spawn(&agent, &["auth", "print-api-key", "--provider", "deepseek"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).starts_with("Error: "),
        "{}",
        stderr_of(&out)
    );

    // An OAuth-configured provider has no API key.
    let out = auth_spawn(&agent, &["auth", "print-api-key", "--provider", "openai"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("configured with OAuth, not an API key"),
        "{}",
        stderr_of(&out)
    );

    // print-bearer-token: the stored OAuth access token.
    let out = auth_spawn(
        &agent,
        &["auth", "print-bearer-token", "--provider", "openai"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_of(&out), "acc-1\n");

    // --min-expiry: a valid duration passes; an unmet lifetime (the token
    // is far in the future here, so a huge minimum fails) is a typed
    // error; a malformed duration is a typed error.
    let out = auth_spawn(
        &agent,
        &[
            "auth",
            "print-bearer-token",
            "--provider",
            "openai",
            "--min-expiry",
            "30m",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    let out = auth_spawn(
        &agent,
        &[
            "auth",
            "print-bearer-token",
            "--provider",
            "openai",
            "--min-expiry",
            "999999999h",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("minimum lifetime"),
        "{}",
        stderr_of(&out)
    );
    let out = auth_spawn(
        &agent,
        &[
            "auth",
            "print-bearer-token",
            "--provider",
            "openai",
            "--min-expiry",
            "30",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("duration such as 30m or 1h"),
        "{}",
        stderr_of(&out)
    );

    // No OAuth credential: the typed error.
    let out = auth_spawn(
        &agent,
        &["auth", "print-bearer-token", "--provider", "groq"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("not configured with an OAuth bearer token"),
        "{}",
        stderr_of(&out)
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug round 1 (WP5b): a `--min-expiry` whose millisecond product exceeds
/// i64::MAX must reject (the old `now + min` wrapped negative and printed
/// the token), and the boundary/expired semantics stay as before.
#[test]
fn e5s12b_auth_min_expiry_overflow_and_boundaries() {
    let tmp = home("authexpiry");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    // A token with 45 min of life left.
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let write = |expires: i64| {
        let cred = serde_json::json!({"openai":{"type":"oauth","access":"acc-1","refresh":"ref","expires":expires}});
        std::fs::write(agent.join("auth.json"), cred.to_string()).unwrap();
    };
    write(now + 45 * 60_000);

    // Above the requested minimum: the token prints.
    let out = auth_spawn(
        &agent,
        &[
            "auth",
            "print-bearer-token",
            "--provider",
            "openai",
            "--min-expiry",
            "30m",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert_eq!(stdout_of(&out), "acc-1\n");

    // Below it (46 min > the 45 min left): the typed error.
    let out = auth_spawn(
        &agent,
        &[
            "auth",
            "print-bearer-token",
            "--provider",
            "openai",
            "--min-expiry",
            "46m",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("minimum lifetime"),
        "{}",
        stderr_of(&out)
    );

    // The overflow cases: both parse as u64, both multiply past i64::MAX.
    for value in ["3000000000000h", "5184000000000000h"] {
        let out = auth_spawn(
            &agent,
            &[
                "auth",
                "print-bearer-token",
                "--provider",
                "openai",
                "--min-expiry",
                value,
            ],
        );
        assert_eq!(out.status.code(), Some(1), "--min-expiry {value}");
        assert!(
            stderr_of(&out).contains("minimum lifetime"),
            "--min-expiry {value}: {}",
            stderr_of(&out)
        );
        assert_eq!(stdout_of(&out), "", "--min-expiry {value}: no token");
    }

    // An expired token stays a typed error (no minimum requested).
    write(now - 60_000);
    let out = auth_spawn(
        &agent,
        &["auth", "print-bearer-token", "--provider", "openai"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("minimum lifetime"),
        "{}",
        stderr_of(&out)
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug round 1 (WP5b): `auth check` splits the upstream exit phases — a
/// parse failure exits 1, a `validateAuthCommandArgs` failure exits 2.
#[test]
fn e5s12b_auth_check_exit_phases() {
    let tmp = home("authphases");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("auth.json"),
        r#"{"groq":{"type":"api_key","key":"gsk-test"}}"#,
    )
    .unwrap();

    // Parse phase (upstream main.ts:189-204 → exit 1, NOT "invalid").
    for (args, needle) in [
        (&["--provider", "groq", "--bogus"][..], "Unknown option"),
        (
            &["--provider", "groq", "--min-expiry", "30m"][..],
            "only supported by print-bearer-token",
        ),
        (
            &["--provider", "groq", "--no-refresh", "--bogus"][..],
            "Unknown option",
        ),
    ] {
        let mut full = vec!["auth", "check"];
        full.extend(args);
        let out = auth_spawn(&agent, &full);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let err = stderr_of(&out);
        assert!(err.contains(needle), "{args:?}: {err}");
        assert_eq!(stdout_of(&out), "", "{args:?}: nothing on stdout");
    }

    // Validate phase → exit 2 (unchanged).
    for args in [
        vec!["auth", "check"],
        vec!["auth", "check", "--provider", ""],
        vec!["auth", "check", "--provider", "groq", "junk"],
    ] {
        let out = auth_spawn(&agent, &args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(stderr_of(&out).starts_with("Error: "), "{args:?}");
        assert_eq!(stdout_of(&out), "", "{args:?}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug round 2 (WP5b): a single-dash unknown option is an upstream
/// parseArgs *diagnostic* (thrown inside the try → outer catch →
/// `check ? 2 : 1`), and `--` is end-of-options (cli/args.ts:83-91:
/// skip it, the rest becomes positional junk) — not the uniform
/// parse-phase exit 1 the round-1 tag produced.
#[test]
fn e5s12b_auth_check_single_dash_and_end_of_options() {
    let tmp = home("authdash");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();

    // Single-dash unknown option: the parseArgs diagnostic → exit 2 for
    // check (upstream binary: "Error: Unknown option: -z").
    for args in [
        vec!["auth", "check", "-z"],
        vec!["auth", "check", "--provider", "openai", "-z"],
    ] {
        let out = auth_spawn(&agent, &args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = stderr_of(&out);
        assert!(err.contains("Unknown option -z"), "{args:?}: {err}");
        assert_eq!(stdout_of(&out), "", "{args:?}: nothing on stdout");
    }
    // Double-dash stays the parse phase → exit 1 (unchanged).
    let out = auth_spawn(&agent, &["auth", "check", "--bogus"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("Unknown option"),
        "{}",
        stderr_of(&out)
    );
    assert_eq!(stdout_of(&out), "");

    // Bare `--`: end-of-options; no provider → the require error
    // (validate phase) → exit 2.
    let out = auth_spawn(&agent, &["auth", "check", "--"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr_of(&out).contains("require --provider"),
        "{}",
        stderr_of(&out)
    );
    assert_eq!(stdout_of(&out), "");
    // Args after `--` are positional junk → exit 2 (upstream
    // validateAuthCommandArgs: `messages.length > 0`).
    let out = auth_spawn(&agent, &["auth", "check", "--", "--provider", "openai"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr_of(&out).contains("only accept --provider"),
        "{}",
        stderr_of(&out)
    );
    assert_eq!(stdout_of(&out), "");

    // `--` after a valid flag: the check RUNS — no credential for the
    // provider → stdout `not_ready`, exit 1.
    let out = auth_spawn(&agent, &["auth", "check", "--provider", "openai", "--"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout_of(&out), "not_ready\n");

    // Print kind: the same single-dash diagnostic exits 1 (unchanged).
    let out = auth_spawn(&agent, &["auth", "print-api-key", "-z"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("Unknown option -z"),
        "{}",
        stderr_of(&out)
    );
    assert_eq!(stdout_of(&out), "");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn e5s12b_auth_help_and_unknown_command() {
    let tmp = home("authhelp");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // `pi auth` / `auth help`: the help block, exit 0.
    for args in [vec!["auth"], vec!["auth", "help"]] {
        let out = auth_spawn(&agent, &args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        let stdout = stdout_of(&out);
        assert!(
            stdout.contains("pi-rust auth login <provider>"),
            "the upstream help block\n{stdout}"
        );
        assert!(stdout.contains("print-bearer-token"), "{stdout}");
    }
    // An unknown auth command: the typed error, exit 1.
    let out = auth_spawn(&agent, &["auth", "bogus"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_of(&out);
    assert!(err.contains("Unknown auth command \"bogus\""), "{err}");
    assert!(err.contains("pi-rust auth check"), "{err}");
    let _ = std::fs::remove_dir_all(&tmp);
}
