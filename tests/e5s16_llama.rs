//! E5S16 e2e (WP8): the core-native llama.cpp provider — a mock llama.cpp
//! router (the Rust mock-server pattern of tests/e5s12_cli.rs) serves the
//! catalog, the download endpoint (with SSE progress) and the OpenAI wire;
//! the runs are NODE-FREE (the e5s15 Rust-only harness: a packed `core-ext/`
//! and a fake `node` that would mark a spawn — the sidecar-skip report is
//! asserted on every run).
//!
//! Coverage (the task's acceptance criteria):
//! - a catalog model is selectable and streams end-to-end (cache hit: no
//!   POST /models), the bearer key is the env/stored one (default `local`);
//! - a tool-call-capable response streams and executes (two chat requests);
//! - the download path (cache miss): a Hugging Face GGUF spec resolves via
//!   the mocked HF endpoint (mocked `details`), downloads through the router
//!   with progress lines, and the reloaded catalog model streams;
//! - typed errors: unknown model, unreachable server, missing --model;
//! - the sidecar no longer registers the llama built-in (source level).
//!
//! A real GGUF download is a manual smoke, not a CI test (the router does
//! the fetching server-side; the client contract is mocked here).

use serde_json::{json, Value};
use sha2::Digest;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pi-rust")
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pi-rust-e5s16-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---------------------------------------------------------------------------
// The Rust-only harness (the e5s15 pattern: packed core-ext + fake node)
// ---------------------------------------------------------------------------

fn lib_ext() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(windows) {
        "dll"
    } else {
        "so"
    }
}

fn sha256_of(path: &Path) -> String {
    let mut h = sha2::Sha256::new();
    h.update(std::fs::read(path).unwrap());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Serialized (the e5s15 pattern — parallel `cargo build -p hello` into the
/// shared target dir races).
static HELLO_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn packed_hello(tmp: &Path) -> PathBuf {
    let _guard = HELLO_BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let candidates = || {
        ["lib", ""]
            .iter()
            .map(|pre| format!("{pre}hello"))
            .map(|s| {
                repo()
                    .join("target/debug")
                    .join(format!("{s}.{}", lib_ext()))
            })
            .find(|p| p.exists())
    };
    let build = || {
        let st = Command::new("cargo")
            .args(["build", "-p", "hello"])
            .current_dir(repo())
            .output()
            .expect("cargo build of the core extension");
        assert!(
            st.status.success(),
            "cargo build hello: {}",
            String::from_utf8_lossy(&st.stderr)
        );
    };
    build();
    let built = candidates()
        .or_else(|| {
            build();
            candidates()
        })
        .unwrap_or_else(|| panic!("hello cdylib missing in target/debug after retry"));
    let dir = tmp.join("core-ext");
    std::fs::create_dir_all(&dir).unwrap();
    let packed = dir.join(format!("libpi-ext-hello.{}", lib_ext()));
    std::fs::copy(&built, &packed).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        json!({ "extensions": [{ "name": "hello", "apiVersion": 2, "sha256": sha256_of(&packed) }] })
            .to_string(),
    )
    .unwrap();
    dir
}

/// A fake `node` that leaves a marker file — `PI_RUST_NODE` (the sidecar's
/// node), so a spawned sidecar marks the run.
fn fake_node(tmp: &Path) -> PathBuf {
    let marker = tmp.join("node-was-called");
    if cfg!(windows) {
        let p = tmp.join("fake-node.bat");
        std::fs::write(
            &p,
            format!(
                "@echo off\r\n> \"{}\" echo called\r\nexit /b 1\n",
                marker.display()
            ),
        )
        .unwrap();
        p
    } else {
        let p = tmp.join("fake-node.sh");
        std::fs::write(
            &p,
            format!("#!/bin/sh\necho called > {}\nexit 1\n", marker.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }
}

// ---------------------------------------------------------------------------
// The mock llama.cpp router server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct MockCapture {
    method: String,
    path: String,
    auth: Option<String>,
    body: Value,
}

/// The chat response mode: plain text, or a tool call (the two-request
/// flow: tool_call → tool result → final text).
#[derive(Clone)]
enum ChatMode {
    Text,
    ToolCall { path: String },
}

struct LlamaMock {
    base: String,
    captures: Arc<Mutex<Vec<MockCapture>>>,
}

/// The router state: the download flow (requested id, polls so far, done).
#[derive(Default)]
struct RouterState {
    downloading: Option<String>,
    polls: u32,
    downloaded: Option<String>,
    /// Bug round 1 #2 repro: the download is accepted but the entry surfaces
    /// as FAILED in the catalog — no `download_failed` SSE event (the
    /// catalog-only failure path).
    download_fails: bool,
}

const CATALOG_MODEL: &str = "qwen2.5-coder-7b";

impl LlamaMock {
    fn start(chat_mode: ChatMode) -> Self {
        Self::start_with_state(RouterState::default(), chat_mode)
    }

    /// The bug round 1 #2 repro router: `POST /models` is accepted, the
    /// entry surfaces as failed in the catalog, the SSE stream carries no
    /// events.
    fn start_failed_download() -> Self {
        Self::start_with_state(
            RouterState {
                download_fails: true,
                ..Default::default()
            },
            ChatMode::Text,
        )
    }

    fn start_with_state(state: RouterState, chat_mode: ChatMode) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let captures = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(Mutex::new(state));
        let captures_shared = captures.clone();
        // The accept loop runs detached (the test process owns the lifetime).
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(sock) = sock else { break };
                let (c, s, chat_mode) = (captures.clone(), state.clone(), chat_mode.clone());
                std::thread::spawn(move || {
                    let _ = handle_conn(sock, &c, &s, &chat_mode);
                });
            }
        });
        Self {
            base,
            captures: captures_shared,
        }
    }

    /// The captured requests (method + path + auth + body).
    fn captures(&self) -> Vec<MockCapture> {
        self.captures.lock().unwrap().clone()
    }

    fn chat_requests(&self) -> Vec<MockCapture> {
        self.captures()
            .into_iter()
            .filter(|c| c.path.starts_with("/v1/chat/completions"))
            .collect()
    }

    fn download_requests(&self) -> Vec<MockCapture> {
        self.captures()
            .into_iter()
            .filter(|c| c.method == "POST" && c.path == "/models")
            .collect()
    }
}

/// Writes one HTTP response (content-length body) and flushes.
fn write_resp(
    sock: &mut std::net::TcpStream,
    status: &str,
    ctype: &str,
    extra: &str,
    body: String,
) {
    use std::io::Write;
    let resp = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\nconnection: close\r\n{extra}content-length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes());
    let _ = sock.flush();
}

/// Reads one request (headers + the content-length body), dispatches it,
/// writes the response, closes (connection: close — reqwest reconnects).
fn handle_conn(
    mut sock: std::net::TcpStream,
    captures: &Arc<Mutex<Vec<MockCapture>>>,
    state: &Arc<Mutex<RouterState>>,
    chat_mode: &ChatMode,
) -> std::io::Result<()> {
    use std::io::{Read, Write};
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 65536];
    while let Ok(n) = sock.read(&mut tmp) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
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
    let head_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("").to_string();
    let auth = lines.find_map(|l| {
        let (name, value) = l.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("authorization") {
            Some(value.trim().to_string())
        } else {
            None
        }
    });
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_path = parts.next().unwrap_or("/").to_string();
    let (path, _query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_path.clone(), String::new()),
    };
    let body_value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    captures.lock().unwrap().push(MockCapture {
        method: method.clone(),
        path: raw_path.clone(),
        auth,
        body: body_value.clone(),
    });

    match (method.as_str(), path.as_str()) {
        ("GET", "/models") => {
            let mut st = state.lock().unwrap();
            let mut data = vec![json!({
                "id": CATALOG_MODEL,
                "status": {"value": "loaded", "args": ["--ctx-size", "8192"]},
                "source": "preset",
                "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]},
                "meta": {"n_ctx": 8192}
            })];
            if let Some(id) = st.downloading.clone() {
                if st.download_fails {
                    // Bug round 1 #2: the entry is failed in the catalog —
                    // no downloading state, no download_failed event.
                    data.push(json!({"id": id, "status": {
                        "value": "failed", "failed": true, "exit_code": 1
                    }}));
                } else {
                    st.polls += 1;
                    if st.polls < 3 {
                        data.push(json!({
                            "id": id,
                            "status": {"value": "downloading", "progress": {
                                "model.gguf": {"done": 400, "total": 1000}
                            }}
                        }));
                    } else {
                        st.downloaded = Some(id.clone());
                        st.downloading = None;
                        data.push(json!({"id": id, "status": {"value": "loaded"}}));
                    }
                }
            } else if let Some(id) = st.downloaded.clone() {
                data.push(json!({"id": id, "status": {"value": "loaded"}}));
            }
            drop(st);
            write_resp(
                &mut sock,
                "200 OK",
                "application/json",
                "",
                json!({"object": "list", "data": data}).to_string(),
            );
        }
        ("GET", "/props") => {
            write_resp(
                &mut sock,
                "200 OK",
                "application/json",
                "",
                json!({"models_autoload": false, "chat_template": "simple"}).to_string(),
            );
        }
        ("POST", "/models/load") | ("POST", "/models/unload") => {
            write_resp(
                &mut sock,
                "200 OK",
                "application/json",
                "",
                json!({"status": "ok"}).to_string(),
            );
        }
        ("POST", "/models") => {
            // The download request (the router fetches the GGUF server-side).
            let id = body_value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut st = state.lock().unwrap();
            st.downloading = Some(id);
            st.polls = 0;
            st.downloaded = None;
            drop(st);
            write_resp(
                &mut sock,
                "200 OK",
                "application/json",
                "",
                json!({"status": "ok"}).to_string(),
            );
        }
        ("GET", "/models/sse") => {
            // The event stream: progress frames while the download runs,
            // the finished frame at the end (best-effort — the polling path
            // is authoritative; the client tolerates a closed stream).
            let _ = sock.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            if state.lock().unwrap().download_fails {
                // Bug round 1 #2: the catalog-only failure path — the stream
                // carries no events (the client tolerates a closed stream).
                return Ok(());
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let frame = {
                    let st = state.lock().unwrap();
                    match (&st.downloading, &st.downloaded) {
                        (Some(id), _) => Some(json!({
                            "model": id,
                            "event": "download_progress",
                            "data": {"progress": {"model.gguf": {"done": 400, "total": 1000}}}
                        })),
                        (None, Some(id)) => {
                            Some(json!({"model": id, "event": "download_finished"}))
                        }
                        _ => None,
                    }
                };
                match frame {
                    Some(f) => {
                        let msg = format!("data: {f}\n\n");
                        if sock.write_all(msg.as_bytes()).is_err() {
                            break;
                        }
                        let _ = sock.flush();
                        if f["event"] == "download_finished" {
                            break;
                        }
                    }
                    None => {
                        // Not downloading yet (the POST /models may still be
                        // in flight) — wait a beat.
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            return Ok(());
        }
        ("POST", "/v1/chat/completions") => {
            // The OpenAI wire: the second request (carrying the tool result)
            // gets the final text; the first one the configured mode.
            let has_tool_result = body_value
                .get("messages")
                .and_then(Value::as_array)
                .map(|m| {
                    m.iter()
                        .any(|msg| msg.get("role").and_then(Value::as_str) == Some("tool"))
                })
                .unwrap_or(false);
            let body = if has_tool_result {
                chat_sse("tool done")
            } else {
                match chat_mode {
                    ChatMode::Text => chat_sse("mock ok"),
                    ChatMode::ToolCall { path } => {
                        let args = json!({"path": path}).to_string();
                        let chunk = json!({"choices": [{"delta": {
                            "role": "assistant",
                            "tool_calls": [{"index": 0, "id": "call_read_1", "type": "function",
                                "function": {"name": "read", "arguments": args}}]
                        }}]});
                        format!("data: {chunk}\n\ndata: [DONE]\n\n")
                    }
                }
            };
            write_resp(&mut sock, "200 OK", "text/event-stream", "", body);
        }
        _ => {
            write_resp(
                &mut sock,
                "404 Not Found",
                "application/json",
                "",
                json!({"error": {"message": format!("no route for {method} {path}")}}).to_string(),
            );
        }
    }
    Ok(())
}

/// The OpenAI SSE chat body: one content delta + DONE.
fn chat_sse(text: &str) -> String {
    let chunk = json!({"choices": [{"delta": {"role": "assistant", "content": text}}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

// ---------------------------------------------------------------------------
// The mock HuggingFace endpoint
// ---------------------------------------------------------------------------

struct HfMock {
    base: String,
}

impl HfMock {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { break };
                std::thread::spawn(move || {
                    use std::io::{Read, Write};
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    while let Ok(n) = sock.read(&mut tmp) {
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let (status, body) = if req.contains("/api/models/org/test-repo") {
                        (
                            "200 OK",
                            json!({
                                "id": "org/test-repo",
                                "gated": false,
                                "siblings": [
                                    {"rfilename": "test-repo-Q8_0.gguf", "size": 800},
                                    {"rfilename": "test-repo-Q4_K_M-00001-of-00002.gguf", "size": 400},
                                    {"rfilename": "test-repo-Q4_K_M-00002-of-00002.gguf", "size": 600},
                                    {"rfilename": "mmproj-Q4_K_M.gguf", "size": 10}
                                ]
                            })
                            .to_string(),
                        )
                    } else {
                        ("404 Not Found", json!({"error": "not found"}).to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes());
                    let _ = sock.flush();
                });
            }
        });
        Self { base }
    }
}

// ---------------------------------------------------------------------------
// The bounded run (the e5s15 pattern: a hung run fails instead of hanging)
// ---------------------------------------------------------------------------

fn run_bounded(mut cmd: Command, what: &str) -> std::process::Output {
    let mut child = cmd.spawn().expect("spawning pi-rust");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            let _ = status;
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("pi-rust hung ({what}, >120 s) — killed");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    child.wait_with_output().expect("wait")
}

/// One Node-free run against the mocks: packed core-ext + fake node + clean
/// cwd. Env: LLAMA_BASE_URL (+ optional LLAMA_HF_BASE_URL / LLAMA_API_KEY),
/// an isolated HOME, and the Rust-only markers. The skip-report/no-spawn
/// assertions live in [`assert_rust_only`] — a typed-error run fails BEFORE
/// the skip report is printed, so the callers assert as fits.
fn run_llama(
    tmp: &Path,
    core_ext: &Path,
    fake_node_path: &Path,
    llama_base: &str,
    hf_base: Option<&str>,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> std::process::Output {
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let session = tmp.join("session.jsonl");
    let mut cmd = Command::new(bin());
    cmd.arg("--agent-dir")
        .arg(&agent)
        .arg("--session-file")
        .arg(&session)
        .current_dir(tmp) // the clean project dir (no TS extension anywhere)
        .env("HOME", &home)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("LLAMA_API_KEY")
        .env("PI_RUST_CORE_EXT_DIR", core_ext)
        .env("PI_RUST_NODE", fake_node_path)
        .env("LLAMA_BASE_URL", llama_base)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(hf) = hf_base {
        cmd.env("LLAMA_HF_BASE_URL", hf);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    for a in args {
        cmd.arg(a);
    }
    run_bounded(cmd, &args.join(" "))
}

/// The Node-free assertions: the sidecar-skip report on stderr and no Node
/// spawn (the fake-node marker).
fn assert_rust_only(tmp: &Path, out: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Rust-only run (no TS extensions)"),
        "missing the sidecar-skip report: {stderr}"
    );
    assert!(
        !tmp.join("node-was-called").exists(),
        "a Node process was spawned on a Rust-only run; stderr: {stderr}"
    );
}

/// The session's assistant texts (in entry order).
fn assistant_texts(session: &Path) -> Vec<String> {
    std::fs::read_to_string(session)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get("type").and_then(Value::as_str) == Some("message"))
        .filter(|v| v["message"]["role"].as_str() == Some("assistant"))
        .map(|v| {
            v["message"]["content"]
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// The session's tool surface: `(name, detail)` pairs — the assistant
/// message's `toolCall` content blocks (detail: the arguments JSON) and the
/// `toolResult` messages (detail: the concatenated result text).
fn tool_entries(session: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(session)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|v| {
            let m = v.get("message")?;
            match m.get("role").and_then(Value::as_str)? {
                "assistant" => {
                    let mut out = Vec::new();
                    for b in m.get("content").and_then(Value::as_array)? {
                        if b.get("type").and_then(Value::as_str) == Some("toolCall") {
                            out.push((
                                b.get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                b.get("arguments")
                                    .or_else(|| b.get("input"))
                                    .map(|a| a.to_string())
                                    .unwrap_or_default(),
                            ));
                        }
                    }
                    Some(out)
                }
                "toolResult" => Some(vec![(
                    m.get("toolName")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    m.get("content")
                        .and_then(Value::as_array)
                        .map(|blocks| {
                            blocks
                                .iter()
                                .filter_map(|b| b.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("")
                        })
                        .unwrap_or_default(),
                )]),
                _ => None,
            }
        })
        .flatten()
        .collect()
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

/// Acceptance 1: on a Node-free run the catalog model is selectable and
/// streams end-to-end — and it is a cache HIT (no POST /models; the model
/// was already in the router catalog).
#[test]
fn e5s16_catalog_model_streams_end_to_end() {
    let tmp = tmp_dir("stream");
    let core_ext = packed_hello(&tmp);
    let fake_node = fake_node(&tmp);
    let mock = LlamaMock::start(ChatMode::Text);
    let out = run_llama(
        &tmp,
        &core_ext,
        &fake_node,
        &mock.base,
        None,
        &[],
        &["--provider", "llama", "--model", CATALOG_MODEL, "hi"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "run failed\n{stderr}");
    assert_rust_only(&tmp, &out);
    let session = tmp.join("session.jsonl");
    let texts = assistant_texts(&session);
    assert!(
        texts.iter().any(|t| t.contains("mock ok")),
        "the streamed response is missing: {texts:?}\nstderr: {stderr}"
    );
    let chats = mock.chat_requests();
    assert_eq!(chats.len(), 1, "one chat request: {:?}", chats);
    assert_eq!(
        chats[0].body.get("model").and_then(Value::as_str),
        Some(CATALOG_MODEL)
    );
    // The default bearer for a local server (upstream `?? "local"`).
    assert_eq!(chats[0].auth.as_deref(), Some("Bearer local"));
    // Cache hit: the catalog was read, nothing was downloaded.
    assert!(mock.download_requests().is_empty());
    assert!(
        mock.captures()
            .iter()
            .any(|c| c.method == "GET" && c.path == "/models"),
        "the router catalog was not consulted"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Acceptance 1 (tool-call-capable): the streamed tool call executes
/// (two chat requests — the second carries the tool result) and the final
/// text lands in the transcript.
#[test]
fn e5s16_tool_call_streams_end_to_end() {
    let tmp = tmp_dir("toolcall");
    let core_ext = packed_hello(&tmp);
    let fake_node = fake_node(&tmp);
    let secret = tmp.join("secret.txt");
    std::fs::write(&secret, "llama-e2e-secret").unwrap();
    let mock = LlamaMock::start(ChatMode::ToolCall {
        path: secret.to_string_lossy().into_owned(),
    });
    let out = run_llama(
        &tmp,
        &core_ext,
        &fake_node,
        &mock.base,
        None,
        &[],
        &[
            "--provider",
            "llama",
            "--model",
            CATALOG_MODEL,
            "read the file",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "run failed\n{stderr}");
    assert_rust_only(&tmp, &out);
    let session = tmp.join("session.jsonl");
    let entries = tool_entries(&session);
    assert!(
        entries
            .iter()
            .any(|(name, text)| name == "read" && text.contains("llama-e2e-secret")),
        "the tool call did not execute: {entries:?}\nstderr: {stderr}"
    );
    let texts = assistant_texts(&session);
    assert!(
        texts.iter().any(|t| t.contains("tool done")),
        "the final text is missing: {texts:?}"
    );
    let chats = mock.chat_requests();
    assert_eq!(chats.len(), 2, "two chat requests: {:?}", chats);
    assert!(
        chats[1].body["messages"]
            .as_array()
            .map(|m| m
                .iter()
                .any(|msg| msg.get("role").and_then(Value::as_str) == Some("tool")))
            .unwrap_or(false),
        "the second request carries the tool result"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The LLAMA_API_KEY seam (upstream `credential?.key ?? env LLAMA_API_KEY`).
#[test]
fn e5s16_llama_api_key_env_reaches_the_server() {
    let tmp = tmp_dir("apikey");
    let core_ext = packed_hello(&tmp);
    let fake_node = fake_node(&tmp);
    let mock = LlamaMock::start(ChatMode::Text);
    let out = run_llama(
        &tmp,
        &core_ext,
        &fake_node,
        &mock.base,
        None,
        &[("LLAMA_API_KEY", "sk-llama-test")],
        &["--provider", "llama", "--model", CATALOG_MODEL, "hi"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "run failed\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_rust_only(&tmp, &out);
    let chats = mock.chat_requests();
    assert_eq!(
        chats.last().and_then(|c| c.auth.clone()),
        Some("Bearer sk-llama-test".into())
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Acceptance 2 (the download path — cache MISS): a bare Hugging Face repo
/// spec resolves its quantization via the mocked HF endpoint (Q4_K_M — the
/// upstream "recommended"), downloads through the router with progress
/// lines, and the reloaded catalog model streams.
#[test]
fn e5s16_download_path_progress_and_select() {
    let tmp = tmp_dir("download");
    let core_ext = packed_hello(&tmp);
    let fake_node = fake_node(&tmp);
    let mock = LlamaMock::start(ChatMode::Text);
    let hf = HfMock::start();
    let out = run_llama(
        &tmp,
        &core_ext,
        &fake_node,
        &mock.base,
        Some(&hf.base),
        &[],
        &["--provider", "llama", "--model", "org/test-repo", "hi"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "run failed\n{stderr}");
    assert_rust_only(&tmp, &out);
    // The download went through the router with the resolved quantization.
    let downloads = mock.download_requests();
    assert_eq!(downloads.len(), 1, "one download request: {downloads:?}");
    assert_eq!(
        downloads[0].body.get("model").and_then(Value::as_str),
        Some("org/test-repo:Q4_K_M")
    );
    // Progress lines (the status-line stand-in for the upstream progress
    // UI): the pinned mock progress (400 B / 1000 B → 40%).
    assert!(
        stderr.contains("Downloading model — 400 B / 1000 B (40%)"),
        "no download progress lines: {stderr}"
    );
    // The reloaded catalog model streams (the downloaded id is the model).
    let chats = mock.chat_requests();
    assert_eq!(
        chats
            .last()
            .and_then(|c| c.body.get("model").and_then(Value::as_str)),
        Some("org/test-repo:Q4_K_M")
    );
    let texts = assistant_texts(&tmp.join("session.jsonl"));
    assert!(texts.iter().any(|t| t.contains("mock ok")), "{texts:?}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug round 1 #2: a download that fails WITHOUT a `download_failed` event
/// (the entry surfaces as failed in the catalog only) must be a typed load
/// failure — no driver built, no chat stream (the repro streamed the failed
/// model with exit 0).
#[test]
fn e5s16_failed_download_is_a_typed_error() {
    let tmp = tmp_dir("download-failed");
    let core_ext = packed_hello(&tmp);
    let fake_node = fake_node(&tmp);
    let mock = LlamaMock::start_failed_download();
    // HF unreachable → the warn-and-proceed path (download_id = the repo).
    let out = run_llama(
        &tmp,
        &core_ext,
        &fake_node,
        &mock.base,
        Some("http://127.0.0.1:1"),
        &[],
        &["--provider", "llama", "--model", "org/test-repo", "hi"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a failed download must not stream\n{stderr}"
    );
    assert!(
        stderr.contains("Model exited with code 1"),
        "the typed load failure is missing: {stderr}"
    );
    assert!(
        mock.chat_requests().is_empty(),
        "a driver was built for a failed model: {:?}",
        mock.chat_requests()
    );
    assert_eq!(
        mock.download_requests().len(),
        1,
        "the POST /models was made"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Typed errors: an unknown non-GGUF model names the catalog; an
/// unreachable server names the server; a missing --model names the flag.
#[test]
fn e5s16_typed_errors() {
    let tmp = tmp_dir("errors");
    let core_ext = packed_hello(&tmp);
    let fake_node = fake_node(&tmp);
    let mock = LlamaMock::start(ChatMode::Text);

    // Unknown model (no slash — not a GGUF spec).
    let out = run_llama(
        &tmp,
        &core_ext,
        &fake_node,
        &mock.base,
        None,
        &[],
        &["--provider", "llama", "--model", "not-a-model", "hi"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr.contains("not in the llama.cpp server catalog"),
        "{stderr}"
    );

    // Missing --model.
    let out = run_llama(
        &tmp,
        &core_ext,
        &fake_node,
        &mock.base,
        None,
        &[],
        &["--provider", "llama", "hi"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr.contains("--provider llama requires --model"),
        "{stderr}"
    );

    // Unreachable server (a closed port): the typed connection error names it.
    let out = run_llama(
        &tmp,
        &core_ext,
        &fake_node,
        "http://127.0.0.1:1",
        None,
        &[],
        &["--provider", "llama", "--model", CATALOG_MODEL, "hi"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr.contains("Could not reach llama.cpp server at http://127.0.0.1:1"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Acceptance 3 (source level): the sidecar no longer registers the llama
/// built-in — the factory import, the hosting function and its call are gone
/// from bridge.mjs; the smoke pins the negative; codemode hosting is gone too
/// (E5S17 moved it into the core, src/codemode/ — pinned by
/// tests/e5s17_codemode.rs).
#[test]
fn e5s16_sidecar_drops_llama_builtin() {
    let bridge = std::fs::read_to_string(repo().join("sidecar/bridge.mjs")).unwrap();
    assert!(
        !bridge.contains("llamaExtensionFactory"),
        "the sidecar still imports the llama factory"
    );
    assert!(
        !bridge.contains("loadBuiltinLlamaExtension"),
        "the sidecar still hosts the llama built-in"
    );
    assert!(
        !bridge.contains("createBuiltinExtension(\"llama\")"),
        "the sidecar still creates the llama built-in"
    );
    // E5S17 removed the last built-in (codemode) hosting too — the core hosts
    // it natively (src/codemode/); pinned by tests/e5s17_codemode.rs.
    assert!(!bridge.contains("loadBuiltinCodemodeExtension"));
    let smoke = std::fs::read_to_string(repo().join("sidecar/smoke.mjs")).unwrap();
    assert!(
        smoke.contains("llama.cpp NOT advertised"),
        "the smoke does not pin the llama removal"
    );
    assert!(!smoke.contains("llama.cpp native provider registered"));
}
