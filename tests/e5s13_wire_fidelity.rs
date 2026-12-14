//! E5S13 (WP14): provider wire fidelity e2e — the compat flag set honored
//! per provider (a mock proxy that inspects request bodies + headers), the
//! upstream `retry.*` settings (mock endpoint failing N times then
//! succeeding, and exhaustion after exactly the configured count), the
//! cache stats on the wire (mock cache usage → the usage event carries the
//! cache fields), and the E4S2 stream fields (temperature via the model's
//! `samplingParams`, the session id on the wire).
//!
//! Hermetic: a fresh agent dir per run; a local mock proxy (no real
//! provider traffic). The compat surface under test is the models.json
//! `compat` + `samplingParams` + the settings `retry`/`cacheWarming`
//! objects — the same config surface users set.

use serde_json::{json, Value};
use std::process::Command;
use std::sync::{Arc, Mutex};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pi-rust")
}

fn home(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pi-rust-e5s13-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// One queued mock response: status + the full response payload builder.
#[derive(Clone)]
struct MockResponse {
    status: u16,
    /// SSE payload (chunked-framed by the mock) for 200s, plain body otherwise.
    sse: Option<String>,
    body: String,
}

/// A captured request: lowercased header lines + the parsed JSON body.
#[derive(Clone)]
struct Captured {
    headers: Vec<String>,
    body: Value,
}

fn find_subsequence(hay: &[u8], needle: &[u8]) -> Option<usize> {
    (0..=hay.len().saturating_sub(needle.len())).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// The mock proxy: serves the queued responses (the last one repeats),
/// records every request, counts the requests.
struct MockProxy {
    base: String,
    captured: Arc<Mutex<Vec<Captured>>>,
    hits: Arc<std::sync::atomic::AtomicUsize>,
}

impl MockProxy {
    fn start(responses: Vec<MockResponse>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let captured = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (c2, h2) = (captured.clone(), hits.clone());
        std::thread::spawn(move || {
            for n in 0..16 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                use std::io::{Read, Write};
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 65536];
                // Read until the header block + a full body are in.
                while let Ok(k) = sock.read(&mut tmp) {
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..k]);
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
                let headers: Vec<String> = head
                    .lines()
                    .skip(1)
                    .map(|l| l.trim().to_lowercase())
                    .collect();
                let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                c2.lock().unwrap().push(Captured { headers, body: v });
                h2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

                let resp = responses[(n).min(responses.len() - 1)].clone();
                let mut out = format!("HTTP/1.1 {} X\r\n", resp.status);
                match &resp.sse {
                    Some(sse) => {
                        out +=
                            "content-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
                        for line in sse.split_inclusive('\n') {
                            if line.trim().is_empty() {
                                continue;
                            }
                            let b = line.as_bytes();
                            out.push_str(&format!("{:x}\r\n", b.len()));
                            out.push_str(line);
                            out.push_str("\r\n");
                        }
                        out.push_str("0\r\n\r\n");
                    }
                    None => {
                        out += &format!(
                            "content-type: text/plain\r\ncontent-length: {}\r\n\r\n",
                            resp.body.len()
                        );
                        out += &resp.body;
                    }
                }
                let _ = sock.write_all(out.as_bytes());
                let _ = sock.flush();
                let _ = sock.shutdown(std::net::Shutdown::Write);
            }
        });
        Self {
            base,
            captured,
            hits,
        }
    }

    fn sse_ok(text: &str, usage: Option<Value>) -> MockResponse {
        let c1 = json!({"choices":[{"delta":{"role":"assistant","content":text}}]}).to_string();
        let mut sse = format!("data: {c1}\n\n");
        if let Some(u) = usage {
            let c2 = json!({"choices":[],"usage":u}).to_string();
            sse += &format!("data: {c2}\n\n");
        }
        sse += "data: [DONE]\n\n";
        MockResponse {
            status: 200,
            sse: Some(sse),
            body: String::new(),
        }
    }

    fn fail(status: u16, body: &str) -> MockResponse {
        MockResponse {
            status,
            sse: None,
            body: body.to_string(),
        }
    }

    fn captured(&self) -> Vec<Captured> {
        self.captured.lock().unwrap().clone()
    }

    fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Run pi-rust against the proxy with a hermetic agent dir.
    fn run(
        &self,
        agent_dir: &std::path::Path,
        session_file: &std::path::Path,
        args: &[&str],
    ) -> std::process::Output {
        self.run_in(agent_dir, session_file, args, None, &[])
    }

    /// The `run` variant with a working directory (the trust gate reads
    /// `<cwd>/.pi/` — the project-settings tests need it) and extra env
    /// pairs (the Anthropic tests need `ANTHROPIC_BASE_URL`/`ANTHROPIC_API_KEY`).
    fn run_in(
        &self,
        agent_dir: &std::path::Path,
        session_file: &std::path::Path,
        args: &[&str],
        cwd: Option<&std::path::Path>,
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        let home = home("runhome");
        let mut cmd = Command::new(bin());
        for a in args {
            cmd.arg(a);
        }
        cmd.arg("--agent-dir")
            .arg(agent_dir)
            .arg("--session-file")
            .arg(session_file)
            .env("HOME", &home)
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("PI_CODING_AGENT_SESSION_DIR")
            .env_remove("OPENAI_API_KEY")
            .env_remove("OPENAI_BASE_URL")
            .env_remove("ANTHROPIC_API_KEY");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let out = cmd.output().expect("spawning pi-rust");
        let _ = std::fs::remove_dir_all(&home);
        out
    }
}

/// The session id from a session file's header entry.
fn session_id(path: &std::path::Path) -> String {
    let raw = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {path:?}: {e}"));
    raw.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|e| e.get("type").and_then(Value::as_str) == Some("session"))
        .and_then(|e| e.get("id").and_then(Value::as_str).map(str::to_string))
        .expect("session header with an id")
}

/// Write `<agent_dir>/models.json` with one core-native provider.
fn write_models_json(
    agent_dir: &std::path::Path,
    base: &str,
    model: Value,
    provider_compat: Value,
) {
    std::fs::create_dir_all(agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "e5s13wire": {
                    "baseUrl": base,
                    "api": "openai-completions",
                    "apiKey": "test-key",
                    "compat": provider_compat,
                    "models": [model],
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

fn write_settings(agent_dir: &std::path::Path, settings: Value) {
    std::fs::create_dir_all(agent_dir).unwrap();
    std::fs::write(agent_dir.join("settings.json"), settings.to_string()).unwrap();
}

/// AC1 + AC4: the compat fixture — a models.json provider whose `compat` +
/// `samplingParams` change the request the way upstream does, proven by the
/// proxy's captured request (body + headers).
#[test]
fn e5s13_compat_flags_honored_on_the_wire() {
    let tmp = home("compat");
    let agent = tmp.join("agent");
    let session_file = tmp.join("session.jsonl");
    let proxy = MockProxy::start(vec![MockProxy::sse_ok("mock ok", None)]);
    write_models_json(
        &agent,
        &proxy.base,
        json!({
            "id": "m1",
            "reasoning": true,
            "thinkingLevelMap": {"off": "none", "high": "high"},
            "samplingParams": {"temperature": 0.5},
            "compat": {"thinkingFormat": "zai", "cacheControlFormat": "anthropic"},
        }),
        json!({"sendSessionAffinityHeaders": true, "promptCacheKeyMode": "enabled"}),
    );
    let out = proxy.run(
        &agent,
        &session_file,
        &[
            "--provider",
            "e5s13wire",
            "--model",
            "m1",
            "--thinking",
            "high",
            "hi",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "run failed\n{stderr}");
    let caps = proxy.captured();
    assert_eq!(caps.len(), 1, "one request");
    let body = &caps[0].body;
    // thinkingFormat: zai — the zai thinking wire + the mapped effort.
    assert_eq!(
        body["thinking"],
        json!({"type": "enabled", "clear_thinking": false})
    );
    assert_eq!(body["reasoning_effort"], json!("high"));
    // E4S2 stream field: the model's samplingParams (temperature) on the wire.
    assert_eq!(body["temperature"], json!(0.5));
    // cacheControlFormat "anthropic": the cache_control markers.
    let cc = json!({"type": "ephemeral"});
    assert_eq!(body["messages"][0]["content"][0]["cache_control"], cc);
    // The session id on the wire: prompt-cache key + affinity headers.
    let sid = session_id(&session_file);
    assert_eq!(body["prompt_cache_key"], json!(sid));
    let headers = &caps[0].headers;
    assert!(
        headers.contains(&format!("x-session-affinity: {sid}")),
        "{headers:?}"
    );
    assert!(
        headers.contains(&format!("session_id: {sid}")),
        "{headers:?}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// AC1: `cacheWarming: "off"` strips the cache machinery from the request
/// (no cache_control markers, no prompt-cache key) — the affinity headers
/// stay (the completions wire does not gate them on caching).
#[test]
fn e5s13_cache_warming_off_strips_cache_fields() {
    let tmp = home("warmoff");
    let agent = tmp.join("agent");
    let session_file = tmp.join("session.jsonl");
    let proxy = MockProxy::start(vec![MockProxy::sse_ok("mock ok", None)]);
    write_models_json(
        &agent,
        &proxy.base,
        json!({"id": "m1", "compat": {"cacheControlFormat": "anthropic"}}),
        json!({"sendSessionAffinityHeaders": true, "promptCacheKeyMode": "enabled"}),
    );
    write_settings(&agent, json!({"cacheWarming": "off"}));
    let out = proxy.run(
        &agent,
        &session_file,
        &["--provider", "e5s13wire", "--model", "m1", "hi"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let caps = proxy.captured();
    let body = &caps[0].body;
    assert!(!body.to_string().contains("cache_control"));
    assert!(body.get("prompt_cache_key").is_none());
    // The affinity headers still ride (no caching gate on this wire).
    let sid = session_id(&session_file);
    assert!(caps[0]
        .headers
        .contains(&format!("x-session-affinity: {sid}")));
    let _ = std::fs::remove_dir_all(&tmp);
}

/// AC2: the mock endpoint fails N times then succeeds → the run succeeds
/// after N retries (the settings `retry.maxRetries` budget).
#[test]
fn e5s13_retry_succeeds_after_configured_retries() {
    let tmp = home("retryok");
    let agent = tmp.join("agent");
    let session_file = tmp.join("session.jsonl");
    let proxy = MockProxy::start(vec![
        MockProxy::fail(500, "boom"),
        MockProxy::fail(502, "boom"),
        MockProxy::sse_ok("mock ok", None),
    ]);
    write_models_json(&agent, &proxy.base, json!({"id": "m1"}), json!({}));
    write_settings(
        &agent,
        json!({"retry": {"maxRetries": 2, "baseDelayMs": 20}}),
    );
    let out = proxy.run(
        &agent,
        &session_file,
        &["--provider", "e5s13wire", "--model", "m1", "hi"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "run failed\n{stderr}");
    assert_eq!(proxy.hits(), 3, "two failures + one success");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// AC2: exceeding maxRetries → the typed error after exactly the configured
/// count (initial call + maxRetries attempts).
#[test]
fn e5s13_retry_exhausted_typed_error_after_exact_count() {
    let tmp = home("retrybad");
    let agent = tmp.join("agent");
    let session_file = tmp.join("session.jsonl");
    let proxy = MockProxy::start(vec![MockProxy::fail(500, "boom")]);
    write_models_json(&agent, &proxy.base, json!({"id": "m1"}), json!({}));
    write_settings(
        &agent,
        json!({"retry": {"maxRetries": 1, "baseDelayMs": 10}}),
    );
    let out = proxy.run(
        &agent,
        &session_file,
        &["--provider", "e5s13wire", "--model", "m1", "hi"],
    );
    assert_ne!(out.status.code(), Some(0), "the run must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("HTTP 500"), "{stderr}");
    assert!(stderr.contains("automatic retries exhausted"), "{stderr}");
    assert_eq!(proxy.hits(), 2, "initial + exactly 1 retry");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// AC2: `retry.enabled: false` → one attempt even on a retryable failure.
#[test]
fn e5s13_retry_disabled_single_attempt() {
    let tmp = home("retryoff");
    let agent = tmp.join("agent");
    let session_file = tmp.join("session.jsonl");
    let proxy = MockProxy::start(vec![MockProxy::fail(500, "boom")]);
    write_models_json(&agent, &proxy.base, json!({"id": "m1"}), json!({}));
    write_settings(&agent, json!({"retry": {"enabled": false}}));
    let out = proxy.run(
        &agent,
        &session_file,
        &["--provider", "e5s13wire", "--model", "m1", "hi"],
    );
    assert_ne!(out.status.code(), Some(0));
    assert_eq!(proxy.hits(), 1, "no retries with retry.enabled false");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// AC3: the mock returns cache usage → the usage event (`--print-usage`)
/// and the session entry carry the cache fields (the TUI status bar
/// consumes the same usage event — pinned by the e5s20 TUI test).
#[test]
fn e5s13_cache_stats_on_usage_event_and_session() {
    let tmp = home("cachestats");
    let agent = tmp.join("agent");
    let session_file = tmp.join("session.jsonl");
    let proxy = MockProxy::start(vec![MockProxy::sse_ok(
        "mock ok",
        Some(json!({"prompt_tokens": 100, "completion_tokens": 50,
                     "prompt_tokens_details": {"cached_tokens": 30}})),
    )]);
    write_models_json(&agent, &proxy.base, json!({"id": "m1"}), json!({}));
    // `--prompt` + `--print-usage`: the headless NDJSON event stream (the
    // M4 usage e2e pattern).
    let out = proxy.run(
        &agent,
        &session_file,
        &[
            "--provider",
            "e5s13wire",
            "--model",
            "m1",
            "--prompt",
            "hi",
            "--print-usage",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "run failed\n{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let usage = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|l| l["kind"] == "usage")
        .expect("a usage event with --print-usage");
    assert_eq!(usage["cacheRead"], 30);
    let file = std::fs::read_to_string(&session_file).unwrap();
    let entry: Value = file
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|e| e.get("type").and_then(Value::as_str) == Some("usage"))
        .expect("a usage entry in the session file");
    assert_eq!(entry["usage"]["cacheRead"], 30);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S13 bug round 1 (HIGH): the "off" level — `--thinking off`,
/// `defaultThinkingLevel: "off"` and the RPC/TUI set + cycle all put
/// `Some("off")` on the driver slot — must send the OFF wire shape for the
/// new `thinkingFormat` branches. Pre-fix, every branch gated on
/// `level.is_some()` and enabled thinking for `Some("off")` (the zai
/// repro: `thinking: enabled` + `reasoning_effort`).
#[test]
fn e5s13_bug_round1_thinking_off_sends_off_wire() {
    let tmp = home("thoff");
    let agent = tmp.join("agent");
    let proxy = MockProxy::start(vec![MockProxy::sse_ok("mock ok", None)]);
    write_models_json(
        &agent,
        &proxy.base,
        json!({
            "id": "m1",
            "reasoning": true,
            "thinkingLevelMap": {"off": "none", "high": "high"},
            "compat": {"thinkingFormat": "zai"},
        }),
        json!({}),
    );
    // Run 1: the CLI flag.
    let out = proxy.run(
        &agent,
        &tmp.join("s1.jsonl"),
        &[
            "--provider",
            "e5s13wire",
            "--model",
            "m1",
            "--thinking",
            "off",
            "hi",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Run 2: the settings default (no flag) — the same `Some("off")` slot.
    write_settings(&agent, json!({"defaultThinkingLevel": "off"}));
    let out = proxy.run(
        &agent,
        &tmp.join("s2.jsonl"),
        &["--provider", "e5s13wire", "--model", "m1", "hi"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let caps = proxy.captured();
    assert_eq!(caps.len(), 2, "two requests");
    for cap in &caps {
        assert_eq!(
            cap.body["thinking"],
            json!({"type": "disabled", "clear_thinking": false}),
            "off must send the zai disabled shape, never enabled"
        );
        assert!(
            cap.body.get("reasoning_effort").is_none(),
            "off must not send an effort field: {}",
            cap.body
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S13 bug round 1 (HIGH): `--thinking off` on the Anthropic wire —
/// both branches. Pre-fix, `Some("off")` sent `thinking: adaptive` +
/// `output_config.effort` (claude-fable-5, the adaptive compat) and
/// `thinking: enabled` + a 16384 budget (the budget branch, an E5S2-era
/// twin of the same root cause). Off must send no thinking block at all.
#[test]
fn e5s13_bug_round1_anthropic_thinking_off_no_thinking_block() {
    let tmp = home("anthoff");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let proxy = MockProxy::start(vec![MockResponse {
        status: 200,
        sse: Some("event: message_stop\ndata: {}\n\n".to_string()),
        body: String::new(),
    }]);
    let base = proxy.base.clone();
    let env = [
        ("ANTHROPIC_BASE_URL", base.as_str()),
        ("ANTHROPIC_API_KEY", "test-key"),
    ];
    // The adaptive branch: catalog claude-fable-5
    // (compat.forceAdaptiveThinking).
    let out = proxy.run_in(
        &agent,
        &tmp.join("s1.jsonl"),
        &[
            "--provider",
            "anthropic",
            "--model",
            "claude-fable-5",
            "--thinking",
            "off",
            "hi",
        ],
        None,
        &env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The budget branch: catalog claude-haiku-4-5 (no adaptive compat).
    let out = proxy.run_in(
        &agent,
        &tmp.join("s2.jsonl"),
        &[
            "--provider",
            "anthropic",
            "--model",
            "claude-haiku-4-5",
            "--thinking",
            "off",
            "hi",
        ],
        None,
        &env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let caps = proxy.captured();
    assert_eq!(caps.len(), 2, "two requests");
    for cap in &caps {
        assert!(
            cap.body.get("thinking").is_none(),
            "off must send no thinking block: {}",
            cap.body
        );
        assert!(
            cap.body.get("output_config").is_none(),
            "off must send no output_config: {}",
            cap.body
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S13 bug round 1 (MED): the project-level `retry`/`cacheWarming`
/// settings — the trusted-project `.pi/settings.json` merge (WP-1103) —
/// are honored. Pre-fix, every driver build re-read the agent-dir
/// `settings.json` directly (`wire_settings`) and silently ignored the
/// merged project values: `retry.maxRetries: 0` in the project file still
/// ran the default budget (3 + 1 = 4 requests).
#[test]
fn e5s13_bug_round1_project_settings_honored() {
    let tmp = home("projset");
    let agent = tmp.join("agent");
    let project = tmp.join("project");
    std::fs::create_dir_all(project.join(".pi")).unwrap();
    std::fs::write(
        project.join(".pi").join("settings.json"),
        json!({"retry": {"maxRetries": 0, "baseDelayMs": 10}, "cacheWarming": "off"}).to_string(),
    )
    .unwrap();
    let proxy = MockProxy::start(vec![
        MockProxy::fail(500, "boom"),
        MockProxy::sse_ok("mock ok", None),
    ]);
    write_models_json(
        &agent,
        &proxy.base,
        json!({"id": "m1"}),
        json!({"cacheControlFormat": "anthropic", "promptCacheKeyMode": "enabled"}),
    );
    // Run 1: the mock 500s — the project `retry.maxRetries: 0` caps the
    // run at the single initial request (pre-fix: 4 = default 3 + 1).
    let out = proxy.run_in(
        &agent,
        &tmp.join("s1.jsonl"),
        &[
            "--provider",
            "e5s13wire",
            "--model",
            "m1",
            "--approve",
            "hi",
        ],
        Some(&project),
        &[],
    );
    assert_ne!(out.status.code(), Some(0), "the run must fail");
    assert_eq!(
        proxy.hits(),
        1,
        "project retry.maxRetries: 0 honored — one attempt, no retries"
    );
    // Run 2: success — the project `cacheWarming: "off"` strips the cache
    // machinery (the T-01 fixture proves the markers ride when active).
    let out = proxy.run_in(
        &agent,
        &tmp.join("s2.jsonl"),
        &[
            "--provider",
            "e5s13wire",
            "--model",
            "m1",
            "--approve",
            "hi",
        ],
        Some(&project),
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(proxy.hits(), 2, "one more request");
    let body = &proxy.captured()[1].body;
    assert!(
        !body.to_string().contains("cache_control"),
        "project cacheWarming: off honored: {body}"
    );
    assert!(body.get("prompt_cache_key").is_none(), "{body}");
    let _ = std::fs::remove_dir_all(&tmp);
}
