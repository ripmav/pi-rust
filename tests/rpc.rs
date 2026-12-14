//! WP-802 end-to-end: `--mode rpc` speaks the upstream RPC surface so the
//! UPSTREAM RPC client (from the pinned commit) can drive pi-rust.
//! Acceptance mapping (upstream rpc-types.ts @ 64a15f4): init = client
//! start(), `prompt` = the command, tool-result = observed events
//! (toolCallId correlation), quit = SIGTERM -> exit 143.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

/// Spawns `pi-rust --mode rpc ...` with stdin/stdout pipes kept open.
/// `cwd` is the project dir (the context-file ancestor walk starts there —
/// E5S1: the prompt-shape tests pin it hermetically).
fn spawn_rpc(cwd: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pi-rust"));
    cmd.arg("--mode").arg("rpc");
    for a in args {
        cmd.arg(a);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.spawn().expect("spawning pi-rust rpc")
}

fn pump(child: &mut Child, sink: Arc<Mutex<Vec<String>>>) -> std::thread::JoinHandle<()> {
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            match line {
                Ok(l) => sink.lock().unwrap().push(l),
                Err(_) => break,
            }
        }
    })
}

fn wait_for(sink: &Arc<Mutex<Vec<String>>>, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let lines = sink.lock().unwrap().clone();
        for l in &lines {
            let t = l.trim();
            if t.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(t) {
                if v.get(what)
                    .and_then(Value::as_str)
                    .is_some_and(|x| x == "response")
                    && pred(&v)
                {
                    return v;
                }
                if pred(&v) {
                    return v;
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timeout waiting for predicate; lines: {lines:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn lines_json(sink: &Arc<Mutex<Vec<String>>>) -> Vec<Value> {
    sink.lock()
        .unwrap()
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap_or_else(|e| panic!("bad line {l}: {e}")))
        .collect()
}

/// (1) Echo-mode prompt round-trip: response disposition, the event stream
/// (upstream names), `agent_settled`, unknown-command error, EOF -> exit 0.
#[test]
fn wp802_rpc_prompt_roundtrip_echo() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-rpc1-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // init = just spawn: the process idles on stdin (upstream: no handshake).
    writeln!(
        stdin,
        r#"{{"id":"req_1","type":"prompt","message":"hello"}}"#
    )
    .unwrap();
    let resp = wait_for(&sink, "id", |v| {
        v.get("id").and_then(Value::as_str) == Some("req_1") && v["type"] == "response"
    });
    assert_eq!(resp["command"], "prompt", "{resp}");
    assert_eq!(resp["success"], true, "{resp}");
    assert_eq!(resp["data"]["disposition"], "started", "{resp}");

    // The run settles: the client's idle gate (upstream waitForIdle).
    let settled = wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    assert_eq!(settled["aborted"], false, "{settled}");

    let lines = lines_json(&sink);
    let types: Vec<&str> = lines
        .iter()
        .filter_map(|v| v.get("type").and_then(Value::as_str))
        .collect();
    for expected in [
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "turn_end",
        "agent_end",
        "agent_settled",
    ] {
        assert!(types.contains(&expected), "missing {expected}: {types:?}");
    }
    // User message event carries the prompt text; the echo turn answered it.
    let user = lines
        .iter()
        .find(|v| v["type"] == "message_start" && v["message"]["role"] == "user")
        .expect("user message_start");
    assert!(user.to_string().contains("hello"), "{user}");
    let assistant = lines
        .iter()
        .find(|v| v["type"] == "message_end" && v["message"]["role"] == "assistant")
        .expect("assistant message_end");
    assert!(assistant.to_string().contains("echo: hello"), "{assistant}");

    // Unknown command: the upstream error response shape.
    writeln!(stdin, r#"{{"id":"req_2","type":"nope"}}"#).unwrap();
    let err = wait_for(&sink, "id", |v| {
        v.get("id").and_then(Value::as_str) == Some("req_2") && v["type"] == "response"
    });
    assert_eq!(err["success"], false, "{err}");
    assert_eq!(err["error"], "Unknown command: nope", "{err}");

    // quit = stdin EOF: clean shutdown, exit 0.
    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0 (stderr below)");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A chunked-encoding SSE body helper (same shape as the M2/M4 provider mocks).
fn sse_body(chunks: &[&str]) -> String {
    // Plain body (no chunked encoding — the mock never sets
    // `transfer-encoding: chunked`, so reqwest would misparse it).
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{}data: [DONE]\r\n\r\n",
        chunks.iter().map(|c| format!("data: {c}\r\n\r\n")).collect::<String>()
    )
}

/// A multi-connection SSE mock: serves `responses[i % n]` per accepted
/// connection (up to `max` connections).
fn sse_mock(responses: Vec<String>, max: usize) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let h = std::thread::spawn(move || {
        for conns in 0..max {
            let Ok((mut s, _)) = listener.accept() else {
                break;
            };
            drain_http_request(&mut s);
            let _ = s.set_nodelay(true);
            let resp = &responses[conns % responses.len()];
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        }
    });
    (base, h)
}

/// Drain a full HTTP request (headers + Content-Length body) before
/// responding — a real server drains the body, and responding to a
/// half-sent body and closing aborts the client's send.
fn drain_http_request(s: &mut std::net::TcpStream) {
    use std::io::Read;
    let mut buf = vec![0u8; 262144];
    let mut n = 0usize;
    loop {
        let header_end = buf[..n]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| p + 4);
        if let Some(h) = header_end {
            let raw = String::from_utf8_lossy(&buf[..h]);
            let clen = raw
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("content-length"))
                .and_then(|l| {
                    l.split_once(':')
                        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if n >= h + clen || n >= buf.len() {
                break;
            }
        }
        match s.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
}

/// A single-response SSE mock that sleeps `delay_ms` (after draining the
/// request) before answering — the turn stays in flight long enough to
/// probe a mid-turn session swap (bug round 1, HIGH).
fn slow_sse_mock(
    delay_ms: u64,
    response: String,
    max: usize,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let h = std::thread::spawn(move || {
        for _ in 0..max {
            let Ok((mut s, _)) = listener.accept() else {
                break;
            };
            drain_http_request(&mut s);
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            let _ = s.set_nodelay(true);
            let _ = s.write_all(response.as_bytes());
            let _ = s.flush();
        }
    });
    (base, h)
}

/// A mock that always answers a non-2xx `status` (the provider-error exit
/// path of a run — retried once by the driver, then the turn fails
/// in-stream). Pins the bug-round-2 stuck-flag check: an errored turn must
/// clear the run-active flag and leave the session-swap gate open.
fn status_mock(status: u16, body: &str, max: usize) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let body = body.to_string();
    let h = std::thread::spawn(move || {
        for _ in 0..max {
            let Ok((mut s, _)) = listener.accept() else {
                break;
            };
            drain_http_request(&mut s);
            let resp = format!(
                "HTTP/1.1 {status} Server Error\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        }
    });
    (base, h)
}

/// (2) Tool-event correlation over a real (mock) provider: the toolCallId
/// must flow tool_execution_start -> toolResult message -> tool_execution_end,
/// across two turns, ending in agent_settled.
#[test]
fn wp802_rpc_tool_events_via_mock() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-rpc2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let turn1 = sse_body(&[
        r#"{"choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"tc_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"echo rpc-hi\"}"}}]}}]}"#,
    ]);
    let turn2 = sse_body(&[r#"{"choices":[{"delta":{"role":"assistant","content":"done"}}]}"#]);
    let (base, _server) = sse_mock(vec![turn1, turn2], 4);

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-4o-mini",
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[("OPENAI_API_KEY", "e2e-key"), ("OPENAI_BASE_URL", &base)],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let err_sink = Arc::new(Mutex::new(Vec::new()));
    let err_pump = {
        let mut se = child.stderr.take().unwrap();
        let es = err_sink.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 4096];
            loop {
                match se.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => es.lock().unwrap().extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
        })
    };
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"id":"req_1","type":"prompt","message":"run it"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0));
    let _ = err_pump.join();
    let child_err = err_sink.lock().unwrap().clone();

    let lines = lines_json(&sink);
    let start = lines
        .iter()
        .find(|v| v["type"] == "tool_execution_start")
        .unwrap_or_else(|| {
            panic!(
                "no tool_execution_start:\nlines: {lines:?}\nchild stderr: {}",
                String::from_utf8_lossy(&child_err)
            )
        });
    assert_eq!(start["toolName"], "bash", "{start}");
    let tool_call_id = start["toolCallId"].to_string();
    assert!(
        !tool_call_id.is_empty() && tool_call_id != "null",
        "{start}"
    );
    let end = lines
        .iter()
        .find(|v| v["type"] == "tool_execution_end")
        .expect("tool_execution_end");
    assert_eq!(
        end["toolCallId"].to_string(),
        tool_call_id,
        "correlation: {end} vs {start}"
    );
    assert_eq!(end["isError"], false, "{end}");
    // The toolResult message events carry the same toolCallId.
    let tr_start = lines
        .iter()
        .find(|v| v["type"] == "message_start" && v["message"]["role"] == "toolResult")
        .expect("toolResult message_start");
    assert_eq!(
        tr_start["message"]["toolCallId"].to_string(),
        tool_call_id,
        "{tr_start}"
    );
    let tr_end = lines
        .iter()
        .find(|v| v["type"] == "message_end" && v["message"]["role"] == "toolResult")
        .expect("toolResult message_end");
    assert_eq!(
        tr_end["message"]["toolCallId"].to_string(),
        tool_call_id,
        "{tr_end}"
    );
    // Two turns ran (tool turn + final text turn).
    assert_eq!(
        lines.iter().filter(|v| v["type"] == "turn_end").count(),
        2,
        "{lines:?}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S6 slice a: all 15 openai-completions catalog providers stream a
/// mocked tool-call run e2e (tool_call + tool_result in the transcript),
/// built through the same compat-family arm as openai/groq/…
/// Sequential loop: the shared two-response mock serves connections in
/// order, and each run takes conn 2i (tool turn) then 2i+1 (final turn).
#[test]
fn e5s6a_tool_call_run_per_openai_completions_provider() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s6a-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // Provider → one committed-catalog model id (the run's --model).
    const FAMILY: [(&str, &str); 15] = [
        ("ant-ling", "Ling-2.6-1T"),
        ("baseten", "deepseek-ai/DeepSeek-V4-Flash-0731"),
        ("moonshotai", "kimi-k2.6"),
        ("moonshotai-cn", "kimi-k2.6"),
        ("nvidia", "deepseek-ai/deepseek-v4.1-flash"),
        ("qwen-token-plan", "MiniMax-M2.5"),
        ("qwen-token-plan-cn", "MiniMax-M2.5"),
        ("qwen-token-plan-individual", "deepseek-v4-flash-0731"),
        ("qwen-token-plan-individual-cn", "deepseek-v4-flash-0731"),
        ("xiaomi", "mimo-v2.6-flash"),
        ("xiaomi-token-plan-ams", "mimo-v2.6-flash"),
        ("xiaomi-token-plan-cn", "mimo-v2.6-flash"),
        ("xiaomi-token-plan-sgp", "mimo-v2.6-flash"),
        ("zai", "glm-4.7"),
        ("zai-coding-cn", "glm-4.6v"),
    ];

    let turn1 = sse_body(&[
        r#"{"choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"tc_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"echo e5s6a-ok\"}"}}]}}]}"#,
    ]);
    let turn2 = sse_body(&[r#"{"choices":[{"delta":{"role":"assistant","content":"done"}}]}"#]);
    let (base, _server) = sse_mock(vec![turn1, turn2], FAMILY.len() * 2 + 2);

    for (i, (p, model)) in FAMILY.into_iter().enumerate() {
        let agent = tmp.join(p);
        std::fs::create_dir_all(&agent).unwrap();
        // Stored api_key credential (the WP-303 path the family uses).
        std::fs::write(
            agent.join("auth.json"),
            serde_json::json!({p: {"type": "api_key", "key": format!("key-{p}")}}).to_string(),
        )
        .unwrap();
        let env_name = format!("{p}_BASE_URL").to_uppercase();
        let mut child = spawn_rpc(
            &tmp,
            &[
                "--provider",
                p,
                "--model",
                model,
                "--agent-dir",
                &agent.to_string_lossy(),
                "--session-file",
                &tmp.join(format!("s-{i}.jsonl")).to_string_lossy(),
            ],
            &[(env_name.as_str(), &base)],
        );
        let sink = Arc::new(Mutex::new(Vec::new()));
        let _pump = pump(&mut child, sink.clone());
        let err_sink = Arc::new(Mutex::new(Vec::new()));
        let err_pump = {
            let mut se = child.stderr.take().unwrap();
            let es = err_sink.clone();
            std::thread::spawn(move || {
                use std::io::Read;
                let mut buf = [0u8; 4096];
                loop {
                    match se.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => es.lock().unwrap().extend_from_slice(&buf[..n]),
                        Err(_) => break,
                    }
                }
            })
        };
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"id":"req_1","type":"prompt","message":"run it"}}"#
        )
        .unwrap();
        wait_for(&sink, "type", |v| v["type"] == "agent_settled");
        drop(stdin);
        let status = child.wait().expect("wait");
        let err = String::from_utf8_lossy(&err_sink.lock().unwrap().clone()).to_string();
        assert_eq!(status.code(), Some(0), "{p} exited non-zero:\n{err}");
        let _ = err_pump.join();
        assert_tool_call_transcript(&lines_json(&sink), p);
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The E5S6 slice-a e2e assertions: a tool_call (bash) + its tool_result
/// are in the transcript, correlated by toolCallId, ending in two turns
/// with the mock's final text.
fn assert_tool_call_transcript(lines: &[Value], what: &str) {
    let start = lines
        .iter()
        .find(|v| v["type"] == "tool_execution_start")
        .unwrap_or_else(|| panic!("{what}: no tool_execution_start\nlines: {lines:?}"));
    assert_eq!(start["toolName"], "bash", "{what}: {start}");
    let tool_call_id = start["toolCallId"].to_string();
    assert!(
        !tool_call_id.is_empty() && tool_call_id != "null",
        "{what}: {start}"
    );
    let end = lines
        .iter()
        .find(|v| v["type"] == "tool_execution_end")
        .unwrap_or_else(|| panic!("{what}: no tool_execution_end\nlines: {lines:?}"));
    assert_eq!(
        end["toolCallId"].to_string(),
        tool_call_id,
        "{what}: correlation {end} vs {start}"
    );
    assert_eq!(end["isError"], false, "{what}: {end}");
    // The tool_result is in the transcript (both event ends carry the id).
    for t in ["message_start", "message_end"] {
        let tr = lines
            .iter()
            .find(|v| v["type"] == t && v["message"]["role"] == "toolResult")
            .unwrap_or_else(|| panic!("{what}: no toolResult {t}\nlines: {lines:?}"));
        assert_eq!(
            tr["message"]["toolCallId"].to_string(),
            tool_call_id,
            "{what}: {tr}"
        );
    }
    // Two turns ran (tool turn + final text turn) and the mock's text
    // streamed into the transcript (the last assistant turn carries it).
    assert_eq!(
        lines.iter().filter(|v| v["type"] == "turn_end").count(),
        2,
        "{what}: {lines:?}"
    );
    let assistant = lines
        .iter()
        .rev()
        .find(|v| v["type"] == "message_end" && v["message"]["role"] == "assistant")
        .unwrap_or_else(|| panic!("{what}: no assistant message_end\nlines: {lines:?}"));
    assert!(
        assistant.to_string().contains("done"),
        "{what}: {assistant}"
    );
}

/// A plain-body SSE response for the non-OpenAI wire mocks (anthropic
/// `event:`/`data:` lines, google `data:` lines) — no `data: [DONE]`
/// trailer (both drivers ignore unparseable payloads, the terminal
/// events are the wire's own).
fn sse_raw(body: &str) -> String {
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

/// E5S6 slice b: every (provider, supported api) pair of the six new
/// providers streams a mocked tool-call run e2e — minimax(±cn) on the
/// Anthropic-compatible driver, the four multi-API gateways dispatched per
/// the model's catalog `api` (openai-completions / anthropic-messages /
/// google-generative-ai, model ids from the committed catalog snapshot).
/// Sequential loop: each family's shared two-response mock serves
/// connections in order, each run takes conn 2i (tool turn) then 2i+1
/// (final turn) of its family mock.
#[test]
fn e5s6b_tool_call_run_per_provider_api() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s6b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // (provider, catalog model id, mock family).
    const E5S6B: [(&str, &str, &str); 11] = [
        // Pure anthropic-messages providers.
        ("minimax", "MiniMax-M2.7", "anthropic"),
        ("minimax-cn", "MiniMax-M2.7", "anthropic"),
        // Gateways × their supported wire APIs (one model per api, all
        // from the committed catalog snapshot).
        ("fireworks", "accounts/fireworks/models/glm-5p3", "openai"),
        (
            "fireworks",
            "accounts/fireworks/models/deepseek-v4p1-flash",
            "anthropic",
        ),
        ("opencode", "beam-free", "openai"),
        ("opencode", "claude-fable-5", "anthropic"),
        ("opencode", "gemini-3-flash", "google"),
        ("opencode-go", "beam-free", "openai"),
        ("opencode-go", "claude-haiku-5-5", "anthropic"),
        ("opencode-go", "gemini-4-argon", "google"),
        ("vercel-ai-gateway", "alibaba/qwen-3-14b", "anthropic"),
    ];

    // openai-completions wire (chat/completions SSE).
    let openai_turn1 = sse_body(&[
        r#"{"choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"tc_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"echo e5s6b-ok\"}"}}]}}]}"#,
    ]);
    let openai_turn2 =
        sse_body(&[r#"{"choices":[{"delta":{"role":"assistant","content":"done"}}]}"#]);
    // anthropic-messages wire (messages SSE, event: lines).
    let anthropic_turn1 = sse_raw(concat!(
        "event: message_start\n",
        r#"data: {"message":{"id":"m1","usage":{"input_tokens":5}}}"#,
        "\n\n",
        "event: content_block_start\n",
        r#"data: {"index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"bash"}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"echo e5s6b-ok\"}"}}"#,
        "\n\n",
        "event: content_block_stop\n",
        r#"data: {"index":0}"#,
        "\n\n",
        "event: message_delta\n",
        r#"data: {"delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
        "\n\n",
        "event: message_stop\n",
        r#"data: {}"#,
        "\n\n",
    ));
    let anthropic_turn2 = sse_raw(concat!(
        "event: message_start\n",
        r#"data: {"message":{"id":"m2","usage":{"input_tokens":9}}}"#,
        "\n\n",
        "event: content_block_start\n",
        r#"data: {"index":0,"content_block":{"type":"text"}}"#,
        "\n\n",
        "event: content_block_delta\n",
        r#"data: {"index":0,"delta":{"type":"text_delta","text":"done"}}"#,
        "\n\n",
        "event: content_block_stop\n",
        r#"data: {"index":0}"#,
        "\n\n",
        "event: message_delta\n",
        r#"data: {"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
        "\n\n",
        "event: message_stop\n",
        r#"data: {}"#,
        "\n\n",
    ));
    // google-generative-ai wire (streamGenerateContent SSE) — proves the
    // Google driver works generically with a gateway base URL.
    let google_turn1 = sse_raw(concat!(
        r#"data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"bash","args":{"command":"echo e5s6b-ok"}}}]},"finishReason":"TOOL_USE"}]}"#,
        "\n\n",
    ));
    let google_turn2 = sse_raw(concat!(
        r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP","usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":2,"totalTokenCount":12}}]}"#,
        "\n\n",
    ));

    // Per-family shared mocks: responses[i % 2] per connection, sequential
    // runs (openai: 3 runs, anthropic: 6, google: 2).
    let openai_mock = sse_mock(vec![openai_turn1, openai_turn2], 3 * 2 + 2);
    let anthropic_mock = sse_mock(vec![anthropic_turn1, anthropic_turn2], 6 * 2 + 2);
    let google_mock = sse_mock(vec![google_turn1, google_turn2], 2 * 2 + 2);
    let mock_for = |family: &str| match family {
        "openai" => openai_mock.0.clone(),
        "anthropic" => anthropic_mock.0.clone(),
        _ => google_mock.0.clone(),
    };

    for (i, (p, model, family)) in E5S6B.into_iter().enumerate() {
        let agent = tmp.join(p);
        std::fs::create_dir_all(&agent).unwrap();
        // Stored api_key credential (the WP-303 path the families use).
        std::fs::write(
            agent.join("auth.json"),
            serde_json::json!({p: {"type": "api_key", "key": format!("key-{p}")}}).to_string(),
        )
        .unwrap();
        // The gateway/minimax base override points the wire at the mock
        // (the catalog base URLs are the driver's in production).
        let env_name = format!("{p}_BASE_URL").to_uppercase();
        let base = mock_for(family);
        let mut child = spawn_rpc(
            &tmp,
            &[
                "--provider",
                p,
                "--model",
                model,
                "--agent-dir",
                &agent.to_string_lossy(),
                "--session-file",
                &tmp.join(format!("s-{i}.jsonl")).to_string_lossy(),
            ],
            &[(env_name.as_str(), &base)],
        );
        let sink = Arc::new(Mutex::new(Vec::new()));
        let _pump = pump(&mut child, sink.clone());
        let err_sink = Arc::new(Mutex::new(Vec::new()));
        let err_pump = {
            let mut se = child.stderr.take().unwrap();
            let es = err_sink.clone();
            std::thread::spawn(move || {
                use std::io::Read;
                let mut buf = [0u8; 4096];
                loop {
                    match se.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => es.lock().unwrap().extend_from_slice(&buf[..n]),
                        Err(_) => break,
                    }
                }
            })
        };
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"id":"req_1","type":"prompt","message":"run it"}}"#
        )
        .unwrap();
        wait_for(&sink, "type", |v| v["type"] == "agent_settled");
        drop(stdin);
        let status = child.wait().expect("wait");
        let err = String::from_utf8_lossy(&err_sink.lock().unwrap().clone()).to_string();
        assert_eq!(
            status.code(),
            Some(0),
            "{p}/{model} exited non-zero:\n{err}"
        );
        let _ = err_pump.join();
        assert_tool_call_transcript(&lines_json(&sink), &format!("{p}/{model}"));
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S6 bug round 1 regression guard: a models.json entry for a multi-API
/// gateway keeps precedence over the bundled catalog for a colliding model
/// id (the pre-slice-b behavior). Hermetic agent dir (no auth.json) and
/// cleared opencode env: the run must hit the models.json baseUrl (the
/// mock) with the models.json apiKey. On the regressed path the run dies
/// with "no credentials for provider opencode" (no auth.json, no known env
/// var for opencode) and never reaches the mock.
#[test]
fn e5s6b_models_json_entry_wins_over_bundled_gateway() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s6b-mj-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // Recording mock: stores each raw request, answers a one-turn
    // openai-completions SSE echo.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_s = seen.clone();
    let _server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let resp = sse_body(&[
            r#"{"choices":[{"delta":{"role":"assistant","content":"models-json-won"}}]}"#,
        ]);
        for _ in 0..2 {
            let Ok((mut s, _)) = listener.accept() else {
                break;
            };
            let mut buf = vec![0u8; 65536];
            let mut n = 0usize;
            loop {
                match s.read(&mut buf[n..]) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => {
                        n += k;
                        if n > 4 && buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            seen_s
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        }
    });

    // The hermetic agent dir: a models.json entry for opencode/beam-free —
    // beam-free is a bundled-catalog id (the colliding case; the in-crate
    // owner_rules test pins the collision) — the user's baseUrl + apiKey.
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("models.json"),
        serde_json::json!({
            "providers": {
                "opencode": {
                    "api": "openai-completions",
                    "baseUrl": base,
                    "apiKey": "user-key",
                    "models": [{ "id": "beam-free", "name": "Beam Free" }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "opencode",
            "--model",
            "beam-free",
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        // Hermetic env: the regressed (catalog-dispatch) path cannot
        // authenticate (no auth.json, no known env var for opencode) and
        // cannot reach the mock (no base override).
        &[("OPENCODE_API_KEY", ""), ("OPENCODE_BASE_URL", "")],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let err_sink = Arc::new(Mutex::new(Vec::new()));
    let err_pump = {
        let mut se = child.stderr.take().unwrap();
        let es = err_sink.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 4096];
            loop {
                match se.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => es.lock().unwrap().extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
        })
    };
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"id":"req_1","type":"prompt","message":"run it"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    drop(stdin);
    let status = child.wait().expect("wait");
    let err = String::from_utf8_lossy(&err_sink.lock().unwrap().clone()).to_string();
    assert_eq!(
        status.code(),
        Some(0),
        "models.json gateway run exited non-zero:\n{err}"
    );
    let _ = err_pump.join();

    // The transcript carries the mock's text: the models.json baseUrl was
    // hit (the catalog base is unreachable here — no opencode credential).
    let lines = lines_json(&sink);
    let assistant = lines
        .iter()
        .rev()
        .find(|v| v["type"] == "message_end" && v["message"]["role"] == "assistant")
        .unwrap_or_else(|| panic!("no assistant message_end\nlines: {lines:?}"));
    assert!(
        assistant.to_string().contains("models-json-won"),
        "mock text missing from transcript: {assistant}"
    );

    // The request carried the models.json apiKey (the user's credential,
    // not auth.json/env) for the colliding model id.
    let reqs = seen.lock().unwrap().clone();
    assert!(!reqs.is_empty(), "the mock was never hit");
    let req = reqs[0].to_lowercase();
    assert!(
        req.contains("authorization: bearer user-key"),
        "models.json apiKey not honored:\n{}",
        reqs[0]
    );
    assert!(req.contains("\"model\":\"beam-free\""), "{}", reqs[0]);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S6 slice c (flip of the WP2 typed-rejection test): the gateway
/// model whose catalog wire API was a typed rejection — opencode/gpt-5,
/// `openai-responses` — now streams a mocked tool-call run e2e through the
/// Responses wire at the gateway's model base URL.
#[test]
fn e5s6c_openai_responses_tool_call_run() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s6c-resp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("auth.json"),
        serde_json::json!({"opencode": {"type": "api_key", "key": "key-opencode"}}).to_string(),
    )
    .unwrap();
    let (base, _server) = responses_mock(2 * 2 + 2, "e5s6c-ok");
    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "opencode",
            "--model",
            "gpt-5",
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[("OPENCODE_BASE_URL", &base)],
    );
    assert_tool_call_run_settles(&mut child, "e5s6c/opencode/gpt-5");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The OpenAI Responses wire mock (shared by the openai-responses and the
/// codex-backend runs): conn % 2 = tool-call turn / final text turn,
/// `response.*` SSE events (upstream processResponsesStream names).
fn responses_mock(max: usize, tag: &str) -> (String, std::thread::JoinHandle<()>) {
    // The arguments payload, and its JSON-string-escaped form (for the
    // `"arguments":"..."` / `"delta":"..."` fields of the wire events).
    let args = serde_json::json!({ "command": format!("echo {tag}") }).to_string();
    let args_escaped = serde_json::json!(args).to_string();
    let line_added = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"bash","arguments":""}}"#;
    let line_delta = format!(
        "data: {{\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":{args_escaped}}}"
    );
    let line_args_done = format!(
        "data: {{\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"item_id\":\"fc_1\",\"arguments\":{args_escaped}}}"
    );
    let line_item_done = format!(
        "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":{args_escaped}}}}}"
    );
    let line_completed = r#"data: {"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":15,"output_tokens":7,"input_tokens_details":{"cached_tokens":5}}}}"#;
    let turn1 = sse_raw(&format!(
        "{}\n\n",
        [
            line_added,
            &line_delta,
            &line_args_done,
            &line_item_done,
            line_completed
        ]
        .join("\n\n")
    ));
    let turn2 = sse_raw(concat!(
        r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","content":[]}}"#,
        "\n\n",
        r#"data: {"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","content_index":0,"delta":"done"}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"done"}]}}"#,
        "\n\n",
        r#"data: {"type":"response.completed","response":{"id":"resp_2","status":"completed","usage":{"input_tokens":10,"output_tokens":2}}}"#,
        "\n\n",
    ));
    sse_mock(vec![turn1, turn2], max)
}

/// E5S6 slice c: the `openai-codex` provider (the codex-backend wire,
/// openai-codex-responses shape) streams a mocked tool-call run e2e —
/// the ChatGPT sign-in token (a JWT with the chatgpt_account_id claim) via
/// the api-key seam, the account-id header, the instructions body, the
/// /codex/responses endpoint.
#[test]
fn e5s6c_codex_backend_tool_call_run() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s6c-codex-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // The ChatGPT sign-in token: a 3-part JWT carrying the account claim.
    let token = jwt_with_account("acct-e5s6c");
    std::fs::write(
        agent.join("auth.json"),
        serde_json::json!({"openai-codex": {"type": "api_key", "key": token}}).to_string(),
    )
    .unwrap();
    let (base, _server) = responses_mock(2 * 2 + 2, "e5s6c-codex");
    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "openai-codex",
            "--model",
            "gpt-5.6-luna",
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[("OPENAI_CODEX_BASE_URL", &base)],
    );
    assert_tool_call_run_settles(&mut child, "e5s6c/openai-codex/gpt-5.6-luna");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S6 slice c: mistral (the mistral-conversations wire) streams a mocked
/// tool-call run e2e — the catalog base URL overridden to the mock.
#[test]
fn e5s6c_mistral_tool_call_run() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s6c-mistral-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("auth.json"),
        serde_json::json!({"mistral": {"type": "api_key", "key": "key-mistral"}}).to_string(),
    )
    .unwrap();
    // Mistral chat/completions SSE (upstream streamSimple shape): the tool
    // call arrives as one delta chunk, the text turn as string content.
    let turn1 = sse_body(&[
        r#"{"id":"m1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"tca_9x8y7z6w5","function":{"name":"bash","arguments":"{\"command\":\"echo e5s6c-ok\"}"}}]}}]}"#,
        r#"{"id":"m1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
    ]);
    let turn2 = sse_body(&[
        r#"{"id":"m2","choices":[{"index":0,"delta":{"content":"done"}}]}"#,
        r#"{"id":"m2","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}"#,
    ]);
    let (base, _server) = sse_mock(vec![turn1, turn2], 2 * 2 + 2);
    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "mistral",
            "--model",
            "codestral-2508",
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[("MISTRAL_BASE_URL", &base)],
    );
    assert_tool_call_run_settles(&mut child, "e5s6c/mistral/codestral-2508");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S6 slice c: typesafe (the typesafe-system-one wire) runs e2e — the
/// protocol is a single non-streaming JSON classification call (no tool
/// surface): the run settles with one turn, and the mock saw POST
/// /systemone with the conversation as the model's state.
#[test]
fn e5s6c_system_one_run() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s6c-sysone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("auth.json"),
        serde_json::json!({"typesafe": {"type": "api_key", "key": "key-typesafe"}}).to_string(),
    )
    .unwrap();
    let (base, seen) = system_one_mock();
    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "typesafe",
            "--model",
            "jev-latest",
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[("TYPESAFE_BASE_URL", &base)],
    );
    assert_system_one_settled(&mut child, &seen, "e5s6c/typesafe/jev-latest");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S6 slice c (completeness round 1): the typesafe-system-one wire
/// THROUGH the per-model gateway dispatch — `vercel-ai-gateway/typesafe-ai/jev`
/// (one of the gateway's 23 `typesafe-system-one` classifier models,
/// catalog base https://ai-gateway.vercel.sh/typesafe/v1; the in-crate
/// dispatch table test pins that base on the driver) selects SystemOne
/// by its catalog `api`: the base override stands in for the model's
/// catalog base, and the run settles as the wire's no-tool single turn
/// with POST /systemone.
#[test]
fn e5s6c_system_one_gateway_dispatch_run() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s6c-sysone-gw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("auth.json"),
        serde_json::json!({"vercel-ai-gateway": {"type": "api_key", "key": "key-vercel-ai-gateway"}})
            .to_string(),
    )
    .unwrap();
    let (base, seen) = system_one_mock();
    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "vercel-ai-gateway",
            "--model",
            "typesafe-ai/jev",
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        // Hyphenated env name — {provider}_BASE_URL uppercased keeps the
        // provider's hyphen (the e5s6b e2e pattern).
        &[("VERCEL-AI-GATEWAY_BASE_URL", &base)],
    );
    assert_system_one_settled(&mut child, &seen, "e5s6c/vercel-ai-gateway/typesafe-ai/jev");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The System One e2e mock: one connection, records the raw request,
/// answers the fixed non-streaming classification JSON (the wire has no
/// tool surface).
fn system_one_mock() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_s = seen.clone();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let body = r#"{"answers":{},"usage":{"input_tokens":12,"output_tokens":3}}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        let Ok((mut s, _)) = listener.accept() else {
            return;
        };
        let mut buf = vec![0u8; 262144];
        let mut n = 0usize;
        // Drain the full request (headers + Content-Length body) before
        // responding — same as the shared sse_mock (a half-sent body +
        // early close aborts the client's send).
        loop {
            let header_end = buf[..n]
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|p| p + 4);
            if let Some(h) = header_end {
                let raw = String::from_utf8_lossy(&buf[..h]);
                let clen = raw
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-length"))
                    .and_then(|l| {
                        l.split_once(':')
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if n >= h + clen || n >= buf.len() {
                    break;
                }
            }
            match s.read(&mut buf[n..]) {
                Ok(0) | Err(_) => break,
                Ok(k) => n += k,
            }
        }
        seen_s
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(&buf[..n]).into_owned());
        let _ = s.write_all(resp.as_bytes());
        let _ = s.flush();
    });
    (base, seen)
}

/// The System One e2e settlement: prompt "run it", wait for
/// agent_settled, clean exit, and the wire's no-tool single turn — the
/// mock saw POST /systemone with the conversation as the model's state.
fn assert_system_one_settled(child: &mut Child, seen: &Arc<Mutex<Vec<String>>>, what: &str) {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"id":"req_1","type":"prompt","message":"run it"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "{what} exited non-zero");
    let req = seen.lock().unwrap().first().cloned().unwrap_or_default();
    let first = req.lines().next().unwrap_or_default().to_string();
    assert!(
        first.contains("POST /systemone"),
        "{what} request line: {first}"
    );
    assert!(
        req.contains("\"state\""),
        "{what} body carries the model state: {req}"
    );
    assert!(
        req.contains("run it"),
        "{what} conversation is the state: {req}"
    );
    // The protocol has no tool surface: one turn, settled, no tool events.
    let lines = lines_json(&sink);
    assert_eq!(
        lines.iter().filter(|v| v["type"] == "turn_end").count(),
        1,
        "{what}: {lines:?}"
    );
    assert!(
        lines.iter().all(|v| v["type"] != "tool_execution_start"),
        "{what}: {lines:?}"
    );
}

/// The E5S6 slice c e2e driver: prompt "run it", wait for agent_settled,
/// clean exit, and the slice-a tool-call transcript assertions.
fn assert_tool_call_run_settles(child: &mut Child, what: &str) {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(child, sink.clone());
    let err_sink = Arc::new(Mutex::new(Vec::new()));
    let err_pump = {
        let mut se = child.stderr.take().unwrap();
        let es = err_sink.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 4096];
            loop {
                match se.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => es.lock().unwrap().extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
        })
    };
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"id":"req_1","type":"prompt","message":"run it"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    drop(stdin);
    let status = child.wait().expect("wait");
    let err = String::from_utf8_lossy(&err_sink.lock().unwrap().clone()).to_string();
    assert_eq!(status.code(), Some(0), "{what} exited non-zero:\n{err}");
    let _ = err_pump.join();
    assert_tool_call_transcript(&lines_json(&sink), what);
}

/// A 3-part JWT whose payload carries the chatgpt_account_id claim
/// (the ChatGPT sign-in token shape the codex wire authenticates with).
fn jwt_with_account(account_id: &str) -> String {
    fn b64url(data: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(A[((n >> 18) & 63) as usize] as char);
            out.push(A[((n >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(A[((n >> 6) & 63) as usize] as char);
            }
            if chunk.len() > 2 {
                out.push(A[(n & 63) as usize] as char);
            }
        }
        out
    }
    let payload = b64url(
        format!(r#"{{"https://api.openai.com/auth":{{"chatgpt_account_id":"{account_id}"}}}}"#)
            .as_bytes(),
    );
    format!("{}.{}.sig", b64url(b"{}"), payload)
}

/// (3) The UPSTREAM RpcClient (pinned dist) drives pi-rust: promptAndWait
/// returns the event stream (incl. agent_settled), stop() SIGTERMs -> 143.
/// WP-1008: unix only — on windows the stop kill is a TerminateProcess
/// (no ctrl-c console event), so the 143 exit path cannot be exercised.
#[cfg(unix)]
#[test]
fn wp802_upstream_rpc_client_drives() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-rpc3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let script = r#"
const { RpcClient } = await import(process.env.UPSTREAM_INDEX);
const args = process.argv.slice(2);
const client = new RpcClient({
    cliPath: process.env.SHIM,
    args: args,
    cwd: process.cwd(),
    env: { ...process.env, PI_RUST_BIN: process.env.PI_RUST_BIN },
});
await client.start();
const events = await client.promptAndWait("hello upstream", undefined, 30000);
const types = events.map((e) => e.type);
if (!types.includes("agent_settled")) {
    console.error("MISSING agent_settled:", JSON.stringify(types));
    process.exit(1);
}
const assistant = events.find((e) => e.type === "message_end" && e.message?.role === "assistant");
if (!JSON.stringify(assistant).includes("echo: hello upstream")) {
    console.error("NO ECHO TURN:", JSON.stringify(assistant));
    process.exit(1);
}
const code = await client.stop();
// stop() sends SIGTERM; upstream parity: clean exit 143.
const exitCode = code ?? 143;
console.log(JSON.stringify({ ok: true, exitCode, types }));
"#;
    let script_path = tmp.join("drive.mjs");
    std::fs::write(&script_path, script).unwrap();
    let out = Command::new("node")
        .current_dir(&tmp)
        .env(
            "SHIM",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/rpc-shim.mjs"),
        )
        .env("PI_RUST_BIN", env!("CARGO_BIN_EXE_pi-rust"))
        .env(
            "UPSTREAM_INDEX",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/upstream/packages/coding-agent/dist/index.js"
            ),
        )
        .arg(&script_path)
        .arg("--agent-dir")
        .arg(tmp.join("agent"))
        .arg("--session-file")
        .arg(tmp.join("s.jsonl"))
        .output()
        .expect("running node");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let v: Value = serde_json::from_str(stdout.trim().lines().next().unwrap())
        .unwrap_or_else(|e| panic!("bad stdout {stdout:?}: {e}"));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["exitCode"], 143, "SIGTERM -> 143: {v}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// (4) Protocol diff vs upstream: identical mock provider, identical command
/// script; the normalized line streams (type + key sets) must match. WP10/
/// E5S3: extended with the new command surface (the harness drives the
/// commands one at a time and documents the v0 event divergences — see
/// tests/fixtures/rpc-diff.mjs).
#[test]
fn wp802_protocol_diff_vs_upstream() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-rpc4-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let harness = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/rpc-diff.mjs");
    let out = Command::new("node")
        .current_dir(&tmp)
        .env("PI_RUST_BIN", env!("CARGO_BIN_EXE_pi-rust"))
        .env(
            "UPSTREAM_CLI",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/upstream/packages/coding-agent/dist/cli.js"
            ),
        )
        .env("TMPDIR", &tmp)
        .arg(harness)
        .output()
        .expect("running node diff harness");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(0),
        "diff harness failed\n{stderr}\nstdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S1: the out-of-the-box system prompt is upstream-shaped (preamble +
/// `<tools>`/`<rules>` + discovered context files + cwd), and the RPC wire
/// carries it as the `SystemMessage.sections` map. The fixture project pins
/// the ancestor walk (global agent-dir file first, then nearest-ancestor
/// first) through the REAL binary.
fn first_system_sections(sink: &Arc<Mutex<Vec<String>>>) -> Value {
    let lines = lines_json(sink);
    lines
        .iter()
        .find(|l| {
            l.get("type").and_then(Value::as_str) == Some("message_end")
                && l.get("message")
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    == Some("system")
        })
        .expect("no system message on the wire")
        .get("message")
        .and_then(|m| m.get("sections"))
        .cloned()
        .expect("system message has no sections")
}

#[test]
fn e5s1_rpc_system_prompt_shape_and_context_walk() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-rpc-e5s1-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let project = tmp.join("proj");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&agent).unwrap();
    // The three context files: global (agent dir), project (cwd), ancestor.
    std::fs::write(agent.join("AGENTS.md"), "Global rule G.").unwrap();
    std::fs::write(project.join("AGENTS.md"), "Project rule A.").unwrap();
    std::fs::write(tmp.join("AGENTS.md"), "Ancestor rule P.").unwrap();

    let mut child = spawn_rpc(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s.jsonl").to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"id":"req_1","type":"prompt","message":"hello"}}"#
    )
    .unwrap();
    let _resp = wait_for(&sink, "id", |v| {
        v.get("id").and_then(Value::as_str) == Some("req_1") && v["type"] == "response"
    });
    let _settled = wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    let _ = child.kill();
    let _ = child.wait();

    let s = first_system_sections(&sink);
    // The upstream default preamble (the placeholder is gone).
    assert_eq!(
        s["preamble"].as_str().unwrap(),
        "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code.",
        "preamble\n{s}"
    );
    // The tools + rules sections (the four built-ins).
    assert!(
        s["tools"]
            .as_str()
            .unwrap()
            .contains("- read: Read file contents"),
        "{s}"
    );
    assert!(
        s["tools"]
            .as_str()
            .unwrap()
            .contains("Additional tools may be available."),
        "{s}"
    );
    assert!(
        s["rules"]
            .as_str()
            .unwrap()
            .contains("- Use bash for file operations like ls, rg, find"),
        "{s}"
    );
    // The discovered context files, in upstream order: global first, then
    // the ancestor walk FARTHEST first (upstream unshifts while walking up,
    // so the cwd's own file comes last — recency in the prompt).
    let pc = s["project_context"]
        .as_str()
        .expect("project_context missing\n{s}");
    let g = pc.find("Global rule G.").expect("global missing\n{pc}");
    let a = pc.find("Project rule A.").expect("project missing\n{pc}");
    let p = pc.find("Ancestor rule P.").expect("ancestor missing\n{pc}");
    assert!(g < p, "global before ancestors\n{pc}");
    assert!(
        p < a,
        "farther ancestor before the cwd's own file (upstream unshift order)\n{pc}"
    );
    assert!(pc.contains("<project_instructions path=\""), "{pc}");
    // The cwd section — compare CANONICAL paths on both sides: the process
    // cwd is canonicalized by the OS on some platforms (macOS: /var →
    // /private/var) but keeps short names on others (Windows: RUNNER~1),
    // while the spawn path is always the raw one.
    let actual = s["cwd"].as_str().unwrap().replace('\\', "/");
    let actual_canon = std::fs::canonicalize(&actual)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or(actual);
    assert_eq!(
        actual_canon,
        project
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/"),
        "{s}"
    );
    // No skills / addendum in this fixture.
    assert!(s.get("skills").is_none() || s["skills"].is_null(), "{s}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S1: a `SYSTEM.md` (replaces the prompt, dropping tools/rules) and an
/// `APPEND_SYSTEM.md` (the `addendum` section) from the agent dir flow into
/// the run's system prompt.
#[test]
fn e5s1_rpc_system_prompt_system_md_replace_and_append() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-rpc-e5s1b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let project = tmp.join("proj");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(agent.join("SYSTEM.md"), "My custom agent preamble.").unwrap();
    std::fs::write(agent.join("APPEND_SYSTEM.md"), "Always cite sources.").unwrap();

    let mut child = spawn_rpc(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s.jsonl").to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"id":"req_1","type":"prompt","message":"hello"}}"#
    )
    .unwrap();
    let _resp = wait_for(&sink, "id", |v| {
        v.get("id").and_then(Value::as_str) == Some("req_1") && v["type"] == "response"
    });
    let _settled = wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    let _ = child.kill();
    let _ = child.wait();

    let s = first_system_sections(&sink);
    assert_eq!(
        s["preamble"].as_str().unwrap(),
        "My custom agent preamble.",
        "SYSTEM.md must replace the preamble\n{s}"
    );
    assert!(
        s.get("tools").is_none() || s["tools"].is_null(),
        "custom preamble drops tools\n{s}"
    );
    assert!(
        s.get("rules").is_none() || s["rules"].is_null(),
        "custom preamble drops rules\n{s}"
    );
    assert_eq!(
        s["addendum"].as_str().unwrap(),
        "Always cite sources.",
        "APPEND_SYSTEM.md must be the addendum\n{s}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

// --- E5S9: the `mcp_servers` system-prompt section (the core MCP host's
// contribution; upstream extensions/mcp/index.ts renderServersSection). ---

/// E5S9 acceptance 5 (prompt shape): with MCP servers configured (codemode +
/// deferred), the system message carries the `mcp_servers` section — the
/// intro naming both reach mechanisms, one line per server (namespace +
/// exposure + the config `description` summary), servers name-sorted.
#[test]
fn e5s9_rpc_mcp_servers_section() {
    let (tmp, project, agent) = e5s4_dirs("e5s9-mcp-section");
    // A codemode server with a description + a deferred server (the fixture
    // project pins the section shape; the servers never need to connect —
    // the section is config-based).
    std::fs::write(
        agent.join("mcp.json"),
        r#"{"mcpServers":{
            "docs": {"url": "http://127.0.0.1:1/m", "description": "Search and read the product documentation"},
            "search-srv": {"url": "http://127.0.0.1:2/m", "exposure": "deferred"}
        }}"#,
    )
    .unwrap();
    let s = rpc_prompt_sections(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s.jsonl").to_string_lossy(),
        ],
    );
    let section = s["mcp_servers"]
        .as_str()
        .unwrap_or_else(|| panic!("no mcp_servers section: {s}"));
    assert!(
        section.starts_with(
            "MCP servers whose tools are not declared to you. Call the tools of `codemode` servers from codemode scripts. Load the tools of `tool_search` servers with `tool_search`."
        ),
        "{section}"
    );
    // Name-sorted; the dash in the server name becomes `_` in the namespace;
    // the description is the summary, the server without one falls back to
    // its (unconnected) state — no summary line yet.
    assert!(
        section.contains("- mcp__docs (codemode): Search and read the product documentation"),
        "{section}"
    );
    assert!(
        section.contains("- mcp__search_srv (tool_search)"),
        "{section}"
    );
    // A direct-only config carries no section (no indirect tools). The
    // command never spawns (a failed connect settles at once — no 10 s
    // await_direct wait for a live direct server).
    std::fs::write(
        agent.join("mcp.json"),
        r#"{"mcpServers":{"direct-one": {"command": "definitely-not-a-cmd", "exposure": "direct"}}}"#,
    )
    .unwrap();
    let s = rpc_prompt_sections(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s2.jsonl").to_string_lossy(),
        ],
    );
    assert!(
        s.get("mcp_servers").is_none(),
        "direct-only config must not render the section: {s}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

// --- E5S4 part 2: tool selection e2e (the prompt's `<tools>` section is
// the model's built-in set; MCP/extension tools are absent in these
// hermetic runs, so the section pins the built-in selection exactly). ---

/// One RPC prompt round-trip → the system message's sections.
fn rpc_prompt_sections(cwd: &std::path::Path, args: &[&str]) -> Value {
    let mut child = spawn_rpc(cwd, args, &[]);
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"id":"req_1","type":"prompt","message":"hello"}}"#
    )
    .unwrap();
    let _resp = wait_for(&sink, "id", |v| {
        v.get("id").and_then(Value::as_str) == Some("req_1") && v["type"] == "response"
    });
    let _settled = wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    let _ = child.kill();
    let _ = child.wait();
    first_system_sections(&sink)
}

fn e5s4_dirs(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let tmp = std::env::temp_dir().join(format!("pi-rust-rpc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let project = tmp.join("proj");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&agent).unwrap();
    (tmp, project, agent)
}

/// e2e acceptance: a run with `--no-tools` exposes no built-ins.
#[test]
fn e5s4_rpc_no_tools_exposes_no_builtins() {
    let (tmp, project, agent) = e5s4_dirs("e5s4-notools");
    let s = rpc_prompt_sections(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s.jsonl").to_string_lossy(),
            "--no-tools",
        ],
    );
    assert_eq!(
        s["tools"].as_str().unwrap(),
        "(none)\n\nAdditional tools may be available.",
        "--no-tools: no built-ins in the prompt\n{s}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// `--tools` modifiers change the default; a plain `--tools` list is an
/// allowlist (upstream cli/args.ts semantics).
#[test]
fn e5s4_rpc_tools_flag_modifiers_and_allowlist() {
    // `+grep` on the default four.
    let (tmp, project, agent) = e5s4_dirs("e5s4-tools-mod");
    let s = rpc_prompt_sections(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s.jsonl").to_string_lossy(),
            "--tools",
            "+grep",
        ],
    );
    let t = s["tools"].as_str().unwrap();
    for name in ["read", "bash", "write", "edit", "grep"] {
        assert!(t.contains(&format!("- {name}:")), "missing {name}\n{t}");
    }
    assert!(!t.contains("- powershell:"), "powershell stays opt-in\n{t}");
    let _ = std::fs::remove_dir_all(&tmp);

    // A plain allowlist: only the listed built-ins.
    let (tmp, project, agent) = e5s4_dirs("e5s4-tools-plain");
    let s = rpc_prompt_sections(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s.jsonl").to_string_lossy(),
            "--tools",
            "read",
        ],
    );
    let t = s["tools"].as_str().unwrap();
    assert!(t.contains("- read:"), "{t}");
    for name in ["bash", "write", "edit", "grep"] {
        assert!(!t.contains(&format!("- {name}:")), "only read allowed\n{t}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The `defaultTools` setting (upstream array form): plain names replace,
/// `+name`/`-name` modify.
#[test]
fn e5s4_rpc_default_tools_setting() {
    let (tmp, project, agent) = e5s4_dirs("e5s4-setting");
    // Replacement: read + bash only.
    std::fs::write(
        agent.join("settings.json"),
        r#"{"defaultTools":["read","bash"]}"#,
    )
    .unwrap();
    let s = rpc_prompt_sections(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s.jsonl").to_string_lossy(),
        ],
    );
    let t = s["tools"].as_str().unwrap();
    assert!(t.contains("- read:") && t.contains("- bash:"), "{t}");
    for name in ["write", "edit", "grep"] {
        assert!(
            !t.contains(&format!("- {name}:")),
            "setting replaces the default\n{t}"
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);

    // Modifiers: the default four minus bash, plus grep.
    let (tmp, project, agent) = e5s4_dirs("e5s4-setting-mod");
    std::fs::write(
        agent.join("settings.json"),
        r#"{"defaultTools":["-bash","+grep"]}"#,
    )
    .unwrap();
    let s = rpc_prompt_sections(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s.jsonl").to_string_lossy(),
        ],
    );
    let t = s["tools"].as_str().unwrap();
    for name in ["read", "write", "edit", "grep"] {
        assert!(t.contains(&format!("- {name}:")), "{t}");
    }
    assert!(!t.contains("- bash:"), "bash removed by -bash\n{t}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// `--exclude-tools` removes the named tools (patterns work).
#[test]
fn e5s4_rpc_exclude_tools() {
    let (tmp, project, agent) = e5s4_dirs("e5s4-exclude");
    let s = rpc_prompt_sections(
        &project,
        &[
            "--agent-dir",
            &agent.to_string_lossy(),
            "--session-file",
            &project.join("s.jsonl").to_string_lossy(),
            "--exclude-tools",
            "bash",
        ],
    );
    let t = s["tools"].as_str().unwrap();
    assert!(!t.contains("- bash:"), "bash excluded\n{t}");
    for name in ["read", "write", "edit"] {
        assert!(t.contains(&format!("- {name}:")), "{t}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

// ============================================================================
// E5S5 slice 2: the in-session lifecycle commands (upstream RPC names).
// The sequence mirrors the interactive handlers: a prompt builds entries,
// then /name, /fork (get_fork_messages + fork), /clone, /tree (get_tree)
// and /session (get_session_stats) run against the live session, and
// new_session resets the identity.
// ============================================================================

/// Send one RPC command and return its response (the upstream wire shape
/// `{id, type: "response", command, success, data?/error?}`). `params` is
/// the raw JSON tail after the command name (`","name":"x"` style).
/// Sends one RPC command line. The params object is merged at the top
/// level (the upstream wire shape — id + type + the command's fields) and
/// serialized with serde_json, so no path is ever interpolated into a JSON
/// string by hand (Windows backslashes would not survive that).
fn rpc_cmd(
    stdin: &mut impl Write,
    sink: &Arc<Mutex<Vec<String>>>,
    id: &str,
    cmd: &str,
    params: &Value,
) -> Value {
    let mut line = serde_json::json!({"id": id, "type": cmd});
    if let Some(obj) = params.as_object() {
        for (k, v) in obj {
            line[k] = v.clone();
        }
    }
    writeln!(stdin, "{line}").expect("sending {id}");
    wait_for(sink, "id", |v| {
        v.get("id").and_then(Value::as_str) == Some(id) && v["type"] == "response"
    })
}

fn header_of(path: &std::path::Path) -> Value {
    serde_json::from_str(
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap()
}

/// Canonical form for path assertions — the product answers with
/// canonical paths (via `current_dir()`), and on macOS the temp dir
/// resolves `/var` → `/private/var`, so string comparison would break.
fn canon(p: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|e| panic!("canonicalizing {p:?}: {e}"))
}

/// E5S5: the session lifecycle over the RPC surface — /name (the upstream
/// sanitization lands in the file), /fork (get_fork_messages + fork,
/// before-message semantics + selectedText), /clone (the no-leaf error,
/// then the whole-copy), /tree (get_tree shape + leafId), /session
/// (get_session_stats shape + counts), and new_session (identity reset,
/// original file untouched).
#[test]
fn e5s5_rpc_session_lifecycle() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // One echo turn: user "hello" + the assistant echo.
    writeln!(stdin, r#"{{"id":"p1","type":"prompt","message":"hello"}}"#).unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    let orig_header = header_of(&session_file);
    let orig_id = orig_header["id"].as_str().unwrap().to_string();

    // ---- /name: the upstream appendSessionInfo sanitization in the file.
    // Newline runs become a single space ("My" + " " + "  Session" keeps
    // the inner gap), then trim.
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "n0",
        "set_session_name",
        &json!({"name":"   "}),
    );
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(r["error"], "Session name cannot be empty", "{r}");

    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "n1",
        "set_session_name",
        &json!({"name":"My\n\n  Session"}),
    );
    assert_eq!(r["success"], true, "{r}");
    let file_raw = std::fs::read_to_string(&session_file).unwrap();
    assert!(
        file_raw.contains(r#""name":"My   Session""#),
        "sanitized name persisted: {file_raw}"
    );

    // ---- /session (stats): shape + the echo turn's counts. The fake
    // driver reports no usage, so tokens/cost are zero (the scan itself
    // is pinned in the session::wp4a_tests unit test).
    let r = rpc_cmd(&mut stdin, &sink, "st1", "get_session_stats", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    let d = &r["data"];
    assert_eq!(d["sessionId"], orig_id, "{d}");
    assert_eq!(
        d["sessionFile"],
        session_file.to_string_lossy().into_owned(),
        "{d}"
    );
    assert_eq!(d["userMessages"], 1, "{d}");
    assert_eq!(d["assistantMessages"], 1, "{d}");
    assert_eq!(d["totalMessages"], 2, "{d}");
    assert_eq!(d["toolCalls"], 0);
    assert_eq!(d["toolResults"], 0);
    for k in ["input", "output", "cacheRead", "cacheWrite", "total"] {
        assert_eq!(d["tokens"][k], 0, "{d}");
    }
    assert_eq!(d["cost"], 0.0, "{d}");

    // ---- /tree (get_tree): the v3 entry tree + the current leaf.
    // All entries after the header: user, assistant, and the session_info
    // from /name above (the leaf is the LAST entry, whatever its type).
    let entry_ids: Vec<String> = file_raw
        .lines()
        .skip(1)
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|e| e["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(entry_ids.len(), 3, "{file_raw}");
    let r = rpc_cmd(&mut stdin, &sink, "t1", "get_tree", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    let leaf = r["data"]["leafId"].as_str().unwrap();
    assert_eq!(leaf, entry_ids[2].as_str(), "leaf is the last entry: {r}");
    let mut seen: Vec<String> = Vec::new();
    fn walk_tree(node: &Value, seen: &mut Vec<String>) {
        if let Some(id) = node["entry"]["id"].as_str() {
            seen.push(id.to_string());
        }
        if let Some(children) = node["children"].as_array() {
            for c in children {
                walk_tree(c, seen);
            }
        }
    }
    for root in r["data"]["tree"].as_array().unwrap() {
        walk_tree(root, &mut seen);
    }
    assert_eq!(seen, entry_ids, "tree covers the chain in order: {r}");

    // ---- /fork (get_fork_messages + fork): before-message semantics,
    // the selected text comes back for the editor pre-fill.
    let orig_raw = std::fs::read_to_string(&session_file).unwrap();
    let r = rpc_cmd(&mut stdin, &sink, "fm1", "get_fork_messages", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    let msgs = &r["data"]["messages"];
    assert_eq!(msgs.as_array().unwrap().len(), 1, "{msgs}");
    assert_eq!(msgs[0]["text"], "hello", "{msgs}");
    let fork_at = msgs[0]["entryId"].as_str().unwrap().to_string();

    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "f1",
        "fork",
        &json!({"entryId": fork_at}),
    );
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(r["data"]["text"], "hello", "selectedText: {r}");
    assert_eq!(r["data"]["cancelled"], false, "{r}");

    // The fork landed in a NEW file (fork-before-first-message = a fresh
    // session under the parent); the original is untouched.
    let r = rpc_cmd(&mut stdin, &sink, "st2", "get_session_stats", &json!({}));
    let d = &r["data"];
    let fork_file = d["sessionFile"].as_str().unwrap().to_string();
    assert_ne!(fork_file, session_file.to_string_lossy(), "{d}");
    assert_eq!(
        d["sessionId"],
        header_of(std::path::Path::new(&fork_file))["id"]
            .as_str()
            .unwrap()
    );
    assert_eq!(
        d["userMessages"], 0,
        "forked before the first user message: {d}"
    );
    assert_eq!(
        header_of(std::path::Path::new(&fork_file))["parentSession"],
        orig_id,
        "the fork records its parent"
    );
    assert_eq!(
        std::fs::read_to_string(&session_file).unwrap(),
        orig_raw,
        "fork leaves the original alone"
    );

    // ---- /clone on an empty session: the upstream typed error.
    let r = rpc_cmd(&mut stdin, &sink, "c0", "clone", &json!({}));
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(
        r["error"], "Cannot clone session: no current entry selected",
        "{r}"
    );

    // A turn in the fork, then the clone. (The sink accumulates: wait on
    // this turn's echo text, not another agent_settled.)
    writeln!(stdin, r#"{{"id":"p2","type":"prompt","message":"again"}}"#).unwrap();
    wait_for(&sink, "type", |v| {
        v["type"] == "message_end" && v.to_string().contains("echo: again")
    });
    let r = rpc_cmd(&mut stdin, &sink, "c1", "clone", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(r["data"]["cancelled"], false, "{r}");
    let r = rpc_cmd(&mut stdin, &sink, "st3", "get_session_stats", &json!({}));
    let d = &r["data"];
    let clone_file = d["sessionFile"].as_str().unwrap().to_string();
    assert_ne!(clone_file, fork_file, "{d}");
    assert_eq!(d["userMessages"], 1, "the clone keeps the fork's turn: {d}");
    assert_eq!(d["assistantMessages"], 1, "{d}");

    // ---- new_session: a fresh sibling, identity reset, files intact.
    let r = rpc_cmd(&mut stdin, &sink, "ns1", "new_session", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(r["data"]["cancelled"], false, "{r}");
    let r = rpc_cmd(&mut stdin, &sink, "st4", "get_session_stats", &json!({}));
    let d = &r["data"];
    let new_file = d["sessionFile"].as_str().unwrap().to_string();
    assert_ne!(new_file, clone_file, "{d}");
    assert_ne!(
        d["sessionId"],
        header_of(std::path::Path::new(&clone_file))["id"]
            .as_str()
            .unwrap()
    );
    assert_eq!(d["userMessages"], 0, "{d}");
    assert_eq!(
        std::fs::read_to_string(&session_file).unwrap(),
        orig_raw,
        "the original stays intact"
    );

    // quit = stdin EOF: clean shutdown, exit 0.
    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5: fork validates the entry — a non-user entry (or an unknown id)
/// is the upstream typed error, not a silent no-op.
#[test]
fn e5s5_rpc_fork_rejects_non_user_entries() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    writeln!(stdin, r#"{{"id":"p1","type":"prompt","message":"hello"}}"#).unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    // The assistant entry id (the second message entry in the file).
    let entry_ids: Vec<String> = std::fs::read_to_string(&session_file)
        .unwrap()
        .lines()
        .skip(1)
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["type"] == "message")
        .filter_map(|e| e["id"].as_str().map(str::to_string))
        .collect();
    let assistant_id = entry_ids[1].clone();

    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "f1",
        "fork",
        &json!({"entryId": assistant_id}),
    );
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(r["error"], "Invalid entry ID for forking", "{r}");

    let r = rpc_cmd(&mut stdin, &sink, "f2", "fork", &json!({"entryId":"nope"}));
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(r["error"], "Invalid entry ID for forking", "{r}");

    // The session is unchanged: still the original file with the turn.
    let r = rpc_cmd(&mut stdin, &sink, "st1", "get_session_stats", &json!({}));
    assert_eq!(
        r["data"]["sessionFile"],
        session_file.to_string_lossy().into_owned(),
        "{r}"
    );
    assert_eq!(r["data"]["userMessages"], 1, "{r}");

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0));
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5 bug round 1 (HIGH): a session swap while a turn is in flight used
/// to redirect the running turn's reply into the NEW file — the assistant
/// message landed there with `parentId=None` (orphaned; its parent user
/// message stayed in the old file, which kept the prompt with no reply).
/// The swap is now the typed rejection naming the blocked action, and the
/// in-flight turn settles into the ORIGINAL file. Mock-slow provider (2 s)
/// keeps the turn in flight; the probe point is after `turn_start` (the
/// user message is appended and the model call pending), before the reply.
#[test]
fn e5s5_rpc_session_swap_rejected_while_turn_in_flight() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-inflight-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let resp = sse_body(&[r#"{"choices":[{"delta":{"role":"assistant","content":"slow done"}}]}"#]);
    let (base, _server) = slow_sse_mock(2000, resp, 2);

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-4o-mini",
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[("OPENAI_API_KEY", "e2e-key"), ("OPENAI_BASE_URL", &base)],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // The prompt: in flight once turn_start has passed (the user message
    // is appended, the model call pending on the slow mock).
    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"hello slow"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "turn_start");

    // ---- All three swaps: the typed rejection naming the blocked action
    // (the repo's RPC error object, not a panic and not a silent no-op).
    let r = rpc_cmd(&mut stdin, &sink, "ns1", "new_session", &json!({}));
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(
        r["error"], "cannot start a new session while a turn is in progress",
        "{r}"
    );

    // The fork needs a user entry id — the entry is in the file already
    // (appended before the model call).
    let user_id = std::fs::read_to_string(&session_file)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|e| {
            e.get("type").and_then(Value::as_str) == Some("message")
                && e["message"].get("role").and_then(Value::as_str) == Some("user")
        })
        .and_then(|e| e["id"].as_str().map(str::to_string))
        .expect("user entry appended before the model call");

    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "fk1",
        "fork",
        &json!({"entryId": user_id}),
    );
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(r["error"], "cannot fork while a turn is in progress", "{r}");

    let r = rpc_cmd(&mut stdin, &sink, "cl1", "clone", &json!({}));
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(
        r["error"], "cannot clone while a turn is in progress",
        "{r}"
    );

    // ---- The in-flight turn still settles into the ORIGINAL file: the
    // old file gets its reply, and the reply is NOT orphaned in a sibling.
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    let raw = std::fs::read_to_string(&session_file).unwrap();
    let entries: Vec<Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let messages: Vec<&Value> = entries.iter().filter(|e| e["type"] == "message").collect();
    let roles: Vec<&str> = messages
        .iter()
        .map(|e| e["message"]["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        vec!["user", "assistant"],
        "the in-flight turn settles into the ORIGINAL file: {raw}"
    );
    let assistant = messages[1];
    assert_eq!(
        assistant["parentId"].as_str(),
        Some(user_id.as_str()),
        "the reply is parented to its user message, not orphaned: {assistant}"
    );
    assert!(
        assistant.to_string().contains("slow done"),
        "the mock's reply landed: {assistant}"
    );

    // The session still points at the original file, and no sibling
    // session file was created by the rejected swaps.
    let r = rpc_cmd(&mut stdin, &sink, "st1", "get_session_stats", &json!({}));
    assert_eq!(
        r["data"]["sessionFile"],
        session_file.to_string_lossy().into_owned(),
        "{r}"
    );
    let others: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".jsonl") && n != "s.jsonl")
        .collect();
    assert!(others.is_empty(), "no sibling session file: {others:?}");

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5 fix round (WP4a follow-up): the `started` response must reach the
/// client BEFORE the run's events — upstream writes it synchronously before
/// the run starts. 196ebfd's acceptance-time flag fix reordered the handler
/// to send-before-respond, and the agent task then raced the response: CI's
/// `wp802_protocol_diff_vs_upstream` got `agent_start`/`turn_start` ahead of
/// the response (run 47809775238, 2/2 red). This pins the line order
/// deterministically: with respond-before-send the item is not even queued
/// until after the response is written, so it cannot be beaten.
#[test]
fn e5s5_rpc_prompt_response_precedes_run_events() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let resp = sse_body(&[r#"{"choices":[{"delta":{"role":"assistant","content":"ordered"}}]}"#]);
    let (base, _server) = sse_mock(vec![resp], 2);

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-4o-mini",
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[("OPENAI_API_KEY", "e2e-key"), ("OPENAI_BASE_URL", &base)],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"order pin"}}"#
    )
    .unwrap();
    // Wait until the whole run has settled: `agent_settled` is enqueued
    // after every run event, so both lines under test are in the sink.
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    let lines = lines_json(&sink);
    let resp_idx = lines
        .iter()
        .position(|v| {
            v.get("type").and_then(Value::as_str) == Some("response")
                && v.get("id").and_then(Value::as_str) == Some("p1")
        })
        .expect("the started response");
    assert_eq!(lines[resp_idx]["data"]["disposition"], "started");
    let start_idx = lines
        .iter()
        .position(|v| v["type"] == "agent_start")
        .expect("agent_start");
    assert!(
        resp_idx < start_idx,
        "the `started` response must precede the run's events (upstream order): \
         response @{}, agent_start @{} — head: {:?}",
        resp_idx,
        start_idx,
        lines
            .iter()
            .take(start_idx + 2)
            .map(|v| {
                v.get("type")
                    .or_else(|| v.get("command"))
                    .and_then(Value::as_str)
                    .unwrap_or("?")
            })
            .collect::<Vec<_>>()
    );

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5 bug round 2 (HIGH): the round-1 guard only went live when the
/// agent loop picked the queued item up (`agent_task` stored `run_active`
/// before `run_agent`) — a `prompt` + swap sent back-to-back in one burst
/// raced that pickup: the swap read the flag false and completed, then the
/// user entry the loop appended landed in the OLD file while the reply
/// settled in the NEW one (orphaned, `parentId=None`; the reviewer's
/// `probe_inflight_new.py` reproduced the corruption 3/3 at 0d537ee).
/// `run_active` is now set at ACCEPTANCE — before the "started" response
/// — so the back-to-back swap is the typed rejection and the turn settles
/// into the ORIGINAL file.
#[test]
fn e5s5_rpc_session_swap_rejected_at_acceptance() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-accept-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let resp = sse_body(&[r#"{"choices":[{"delta":{"role":"assistant","content":"slow done"}}]}"#]);
    let (base, _server) = slow_sse_mock(2000, resp, 2);

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-4o-mini",
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[("OPENAI_API_KEY", "e2e-key"), ("OPENAI_BASE_URL", &base)],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // The acceptance race itself: prompt + new_session back-to-back in
    // ONE burst — no wait for turn_start. The rejection must come from
    // the acceptance-time store alone (the agent loop may not have
    // picked the item up yet when the guard runs).
    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"hello slow"}}"#
    )
    .unwrap();
    writeln!(stdin, r#"{{"id":"ns1","type":"new_session"}}"#).unwrap();

    let resp_of = |id: &str| {
        wait_for(&sink, "id", |v| {
            v.get("id").and_then(Value::as_str) == Some(id) && v["type"] == "response"
        })
    };
    let r = resp_of("p1");
    assert_eq!(r["success"], true, "{r}");
    let r = resp_of("ns1");
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(
        r["error"], "cannot start a new session while a turn is in progress",
        "{r}"
    );

    // The in-flight turn still settles into the ORIGINAL file, parented
    // to its user message; no sibling session file; identity unchanged.
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    let raw = std::fs::read_to_string(&session_file).unwrap();
    let entries: Vec<Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let messages: Vec<&Value> = entries.iter().filter(|e| e["type"] == "message").collect();
    let roles: Vec<&str> = messages
        .iter()
        .map(|e| e["message"]["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        vec!["user", "assistant"],
        "the turn settles into the ORIGINAL file: {raw}"
    );
    let user_id = messages[0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        messages[1]["parentId"].as_str(),
        Some(user_id.as_str()),
        "the reply is parented to its user message, not orphaned: {raw}"
    );
    assert!(
        messages[1].to_string().contains("slow done"),
        "the mock's reply landed: {raw}"
    );

    let r = rpc_cmd(&mut stdin, &sink, "st1", "get_session_stats", &json!({}));
    assert_eq!(
        r["data"]["sessionFile"],
        session_file.to_string_lossy().into_owned(),
        "{r}"
    );
    let others: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".jsonl") && n != "s.jsonl")
        .collect();
    assert!(others.is_empty(), "no sibling session file: {others:?}");

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5 bug round 2 (stuck-flag safety): `run_active` now goes up at
/// prompt ACCEPTANCE, so every exit path of a turn must clear it — a
/// stuck-true flag would lock the user out of /new /fork /clone forever.
/// (1) A provider 500 mid-run takes the error path: `new_session` must
/// work again after the errored turn settles. (2) That failed run also
/// exits the agent loop (the channel is dropped); a prompt accepted into
/// the dead channel must not stick the flag either — it gets the typed
/// "Agent is not running" (not a silent "started" lie) and the next swap
/// still works.
#[test]
fn e5s5_rpc_new_session_works_after_errored_turn() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-stuckflag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    // The 500 mock: the settings pin the retry (E5S13: `retry.*`) to one
    // fast attempt, so the run makes two connections; the mock serves up
    // to 4 (`connection: close` keeps the client from pooling).
    let body = r#"{"error":{"message":"boom"}}"#;
    let resp = format!(
        "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    let (base, _server) = slow_sse_mock(0, resp, 4);
    std::fs::create_dir_all(tmp.join("agent")).unwrap();
    std::fs::write(
        tmp.join("agent").join("settings.json"),
        r#"{"retry":{"maxRetries":1,"baseDelayMs":10}}"#,
    )
    .unwrap();

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-4o-mini",
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[("OPENAI_API_KEY", "e2e-key"), ("OPENAI_BASE_URL", &base)],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // Errored turn: the 500 mock (the pinned retry exhausted, then the
    // run fails and the agent loop exits).
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "p1",
        "prompt",
        &json!({"message":"boom please"}),
    );
    assert_eq!(r["success"], true, "{r}");
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    // (1) The error path cleared run_active: new_session works again.
    let r = rpc_cmd(&mut stdin, &sink, "ns1", "new_session", &json!({}));
    assert_eq!(
        r["success"], true,
        "new_session after the errored turn: {r}"
    );
    let r = rpc_cmd(&mut stdin, &sink, "st1", "get_session_stats", &json!({}));
    assert_ne!(
        r["data"]["sessionFile"],
        session_file.to_string_lossy().into_owned(),
        "the swap happened: {r}"
    );

    // (2) The failed run exited the agent loop (channel dropped): a
    // prompt into the dead channel must not stick run_active.
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "p2",
        "prompt",
        &json!({"message":"late"}),
    );
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(r["error"], "Agent is not running", "{r}");
    let r = rpc_cmd(&mut stdin, &sink, "ns2", "new_session", &json!({}));
    assert_eq!(r["success"], true, "the swap gate is not stuck: {r}");

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5 bug round 2: the acceptance→start window. The client sends the
/// prompt and `new_session` BACK-TO-BACK (one burst, nothing awaited
/// between — the round-1 probes reproduced the exact round-1 corruption
/// this way at 0d537ee: the swap won the race against the run's start and
/// the reply was orphaned in the new file). With the flag set at prompt
/// ACCEPTANCE (the RPC handler, before the `started` response), the swap
/// is the typed rejection and the accepted turn settles into the original
/// file. Both lines are processed by the same RPC loop thread, so the
/// rejection is deterministic — no sleep. The post-settle `new_session`
/// pins the clear path (no over-blocking).
#[test]
fn e5s5_rpc_new_session_rejected_on_acceptance_race() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let resp = sse_body(&[r#"{"choices":[{"delta":{"role":"assistant","content":"race done"}}]}"#]);
    let (base, _server) = sse_mock(vec![resp], 2);

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-4o-mini",
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[("OPENAI_API_KEY", "e2e-key"), ("OPENAI_BASE_URL", &base)],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // One burst: the prompt and the swap, nothing awaited between them.
    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"hello race"}}"#
    )
    .unwrap();
    let r = rpc_cmd(&mut stdin, &sink, "ns1", "new_session", &json!({}));
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(
        r["error"], "cannot start a new session while a turn is in progress",
        "{r}"
    );

    // The accepted prompt still runs and settles into the ORIGINAL file
    // (the round-1 corruption: the reply orphaned in a sibling file with
    // parentId=None, the user message stranded in the old file).
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    let raw = std::fs::read_to_string(&session_file).unwrap();
    let entries: Vec<Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let messages: Vec<&Value> = entries.iter().filter(|e| e["type"] == "message").collect();
    let roles: Vec<&str> = messages
        .iter()
        .map(|e| e["message"]["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        vec!["user", "assistant"],
        "the accepted turn settles into the ORIGINAL file: {raw}"
    );
    let user_id = messages[0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        messages[1]["parentId"].as_str(),
        Some(user_id.as_str()),
        "the reply is parented to its user message, not orphaned: {}",
        messages[1]
    );
    assert!(
        messages[1].to_string().contains("race done"),
        "the mock's reply landed: {}",
        messages[1]
    );

    // The rejected swap created no sibling session file.
    let others: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".jsonl") && n != "s.jsonl")
        .collect();
    assert!(others.is_empty(), "no sibling session file: {others:?}");

    // No over-blocking: after the turn settles the flag is cleared and
    // new_session works again (a NEW session file is created).
    let r = rpc_cmd(&mut stdin, &sink, "ns2", "new_session", &json!({}));
    assert_eq!(
        r["success"], true,
        "after the turn settles the swap gate is open again: {r}"
    );
    assert_ne!(
        r["data"]["sessionFile"],
        session_file.to_string_lossy().into_owned(),
        "the post-settle swap creates a NEW session: {r}"
    );

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5 bug round 2: the stuck-flag check. The run-active flag is now set
/// at prompt ACCEPTANCE — if an errored turn (the provider answers 500,
/// retried once, then the run fails in-stream) failed to clear it, the
/// process (still up, idling on stdin) would refuse every /new /fork
/// /clone FOREVER. The errored run settles with the in-stream error
/// events and `new_session` works again.
#[test]
fn e5s5_rpc_new_session_after_errored_turn() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-err-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    // Always 500: the driver retries, then the run fails. The settings
    // pin the retry to one fast attempt (E5S13: the retry is the upstream
    // `retry.*` policy — the test controls the budget), so the run makes
    // exactly two connections (attempt + retry), nothing else to serve.
    let (base, _server) = status_mock(500, r#"{"error":{"message":"mock 500"}}"#, 2);
    std::fs::create_dir_all(tmp.join("agent")).unwrap();
    std::fs::write(
        tmp.join("agent").join("settings.json"),
        r#"{"retry":{"maxRetries":1,"baseDelayMs":10}}"#,
    )
    .unwrap();

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-4o-mini",
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[("OPENAI_API_KEY", "e2e-key"), ("OPENAI_BASE_URL", &base)],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"hello error"}}"#
    )
    .unwrap();

    // The errored run settles: message_end(stopReason=error) → agent_end
    // → agent_settled (the RPC in-stream error events).
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    let lines = lines_json(&sink);
    let err_end = lines
        .iter()
        .find(|v| v["type"] == "message_end" && v["message"]["stopReason"] == "error")
        .expect("the errored turn reports stopReason=error in-stream");
    assert!(
        err_end.to_string().contains("500"),
        "the provider error is surfaced in the error message: {err_end}"
    );

    // The process is still up (the RPC loop idles on stdin) and the swap
    // gate is OPEN again: the errored turn cleared the flag set at
    // acceptance. A stuck-true flag would reject with "while a turn is
    // in progress" forever.
    let r = rpc_cmd(&mut stdin, &sink, "ns1", "new_session", &json!({}));
    assert_eq!(
        r["success"], true,
        "the errored turn must not leave the session-swap gate stuck: {r}"
    );

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

// =====================================================================
// E5S5 slice 3: session I/O — /export (JSONL + HTML), /import, /share,
// /bug over the RPC surface (the TUI closures call the same core apply
// functions).
// =====================================================================

/// E5S5: `export_jsonl` — the upstream `serializeSessionBranch` shape:
/// the header (fresh timestamp, same id/cwd) + the active branch with the
/// parentId links re-linearized (first null). The content is line-level
/// identical to the session entries (ids kept, order kept).
#[test]
fn e5s5_rpc_export_jsonl() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-exp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"hello export"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    // The session entries (root→leaf) as written by the turn.
    let session_raw = std::fs::read_to_string(&session_file).unwrap();
    let session_lines: Vec<Value> = session_raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let session_id = session_lines[0]["id"].as_str().unwrap().to_string();
    let entries: Vec<Value> = session_lines[1..].to_vec();

    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "e1",
        "export_jsonl",
        &json!({"outputPath":"out.jsonl"}),
    );
    assert_eq!(r["success"], true, "{r}");
    let out_path = tmp.join("out.jsonl");
    assert_eq!(
        canon(std::path::Path::new(r["data"]["path"].as_str().unwrap())),
        canon(&out_path),
        "{r}"
    );
    let out_raw = std::fs::read_to_string(&out_path).unwrap();
    let out_lines: Vec<Value> = out_raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Header: the session's own id/cwd, a FRESH timestamp.
    assert_eq!(out_lines[0]["type"], "session");
    assert_eq!(out_lines[0]["version"], 3);
    assert_eq!(out_lines[0]["id"], session_id, "{r}");
    // The header's cwd is the process cwd. Compare canonical forms of
    // BOTH sides: on Windows the process cwd (from %TEMP%) is in 8.3
    // short form (RUNNER~1) while canonicalize returns the long form.
    assert_eq!(
        canon(std::path::Path::new(out_lines[0]["cwd"].as_str().unwrap())),
        canon(&tmp),
        "{r}"
    );
    // Entries: the active branch, ids kept, parentId re-linearized.
    let out_entries = &out_lines[1..];
    assert_eq!(
        out_entries.len(),
        entries.len(),
        "same entry count: {out_raw}"
    );
    assert!(out_entries[0]["parentId"].is_null(), "first entry is root");
    for (i, (a, b)) in entries.iter().zip(out_entries.iter()).enumerate() {
        assert_eq!(a["id"], b["id"], "entry {i} id kept: {out_raw}");
        assert_eq!(a["type"], b["type"], "entry {i} type: {out_raw}");
        if i > 0 {
            assert_eq!(
                b["parentId"],
                out_entries[i - 1]["id"],
                "entry {i} parented to its predecessor: {out_raw}"
            );
        }
    }
    // The user message text survived the export.
    assert!(out_raw.contains("hello export"), "{out_raw}");

    // The default name (no outputPath): `session-<ts>.jsonl` in the cwd.
    let before: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let r = rpc_cmd(&mut stdin, &sink, "e2", "export_jsonl", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    let default_name = r["data"]["path"].as_str().unwrap().to_string();
    let new: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !before.contains(n))
        .collect();
    assert_eq!(new.len(), 1, "exactly one new file: {new:?}");
    assert!(
        new[0].starts_with("session-") && new[0].ends_with(".jsonl"),
        "{new:?}"
    );
    assert!(default_name.ends_with(&new[0]), "{r}");

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5: `export_html` — the transcript content (user + assistant echo),
/// the structure (message cards, the stats block), and escaping of
/// HTML-sensitive transcript content.
#[test]
fn e5s5_rpc_export_html() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-html-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"hello <html> & co"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    let session_id = header_of(&session_file)["id"].as_str().unwrap().to_string();

    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "e1",
        "export_html",
        &json!({"outputPath":"out.html"}),
    );
    assert_eq!(r["success"], true, "{r}");
    let out_path = tmp.join("out.html");
    assert_eq!(
        canon(std::path::Path::new(r["data"]["path"].as_str().unwrap())),
        canon(&out_path),
        "{r}"
    );
    let html = std::fs::read_to_string(&out_path).unwrap();

    // Basic structure.
    for needle in [
        "<!DOCTYPE html>",
        "<title>pi-rust session",
        "class=\"message user\"",
        "class=\"message assistant\"",
    ] {
        assert!(html.contains(needle), "missing {needle}");
    }
    // The transcript content (the user text ESCAPED, the echo reply).
    assert!(
        html.contains("hello &lt;html&gt; &amp; co"),
        "user text escaped:\n{html}"
    );
    assert!(
        html.contains("echo: hello"),
        "assistant echo present:\n{html}"
    );
    assert!(
        !html.contains("<html> & co</div>"),
        "raw transcript HTML must stay escaped"
    );
    // The identity + the stats block.
    assert!(html.contains(&session_id), "session id:\n{html}");
    assert!(
        html.contains("1 user, 1 assistant"),
        "message counts:\n{html}"
    );
    assert!(html.contains("Cost:"), "cost stat:\n{html}");

    // The default name (no outputPath): `pi-rust-session-<basename>.html`
    // in the cwd.
    let before: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let r = rpc_cmd(&mut stdin, &sink, "e2", "export_html", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    let new: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !before.contains(n))
        .collect();
    assert_eq!(
        new,
        vec!["pi-rust-session-s.html"],
        "upstream default name: {new:?}"
    );

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5: the /export → /import round-trip — the exported file is imported
/// (upstream importFromJsonl: the session swaps to it, its id + cwd
/// preserved) and RESUMABLE (a new turn appends to the imported file).
/// A second import of an existing name gets the upstream `-1` suffix
/// (never an overwrite).
#[test]
fn e5s5_rpc_import_roundtrip() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-import-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // A turn, then export it to the session dir (tmp — the store dir).
    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"before import"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    let exported = rpc_cmd(
        &mut stdin,
        &sink,
        "e1",
        "export_jsonl",
        &json!({"outputPath":"exp.jsonl"}),
    );
    assert_eq!(exported["success"], true, "{exported}");
    let orig_id = header_of(&session_file)["id"].as_str().unwrap().to_string();
    let exported_raw = std::fs::read_to_string(tmp.join("exp.jsonl")).unwrap();

    // A fresh session in between (the import must REPLACE it).
    let r = rpc_cmd(&mut stdin, &sink, "ns1", "new_session", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    let fresh_file = rpc_cmd(&mut stdin, &sink, "st1", "get_session_stats", &json!({}))["data"]
        ["sessionFile"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(
        canon(std::path::Path::new(&fresh_file)),
        canon(&session_file),
        "{fresh_file}"
    );

    // The import: the active session becomes the exported file (same id,
    // the source already in the store dir is used in place).
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "i1",
        "import_session",
        &json!({"path":"exp.jsonl"}),
    );
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(r["data"]["sessionId"], orig_id, "id preserved: {r}");
    assert_eq!(r["data"]["cancelled"], false, "{r}");
    assert_eq!(
        canon(std::path::Path::new(
            r["data"]["sessionFile"].as_str().unwrap()
        )),
        canon(&tmp.join("exp.jsonl")),
        "{r}"
    );

    // Resumable: a new turn appends to the IMPORTED file.
    writeln!(
        stdin,
        r#"{{"id":"p2","type":"prompt","message":"after import"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| {
        v["type"] == "message_end" && v.to_string().contains("echo: after import")
    });
    let imported_raw = std::fs::read_to_string(tmp.join("exp.jsonl")).unwrap();
    // The transcript is the exported transcript + the new turn.
    assert!(
        imported_raw.starts_with(&exported_raw),
        "the export's lines are the file's prefix (identical transcript)"
    );
    assert!(imported_raw.contains("after import"), "{imported_raw}");
    let r = rpc_cmd(&mut stdin, &sink, "st2", "get_session_stats", &json!({}));
    assert_eq!(r["data"]["sessionId"], orig_id, "{r}");
    assert_eq!(r["data"]["userMessages"], 2, "{r}");
    // The original session file is untouched.
    let orig_header = header_of(&session_file);
    assert!(
        std::fs::read_to_string(&session_file)
            .unwrap()
            .contains("before import"),
        "the original kept its turn"
    );
    let _ = orig_header;

    // The `-1` suffix: a source OUTSIDE the store dir (upstream:
    // `sourceAlreadyStored` reuses in place, no suffix — that was the
    // first import; a copied source whose name already exists in the
    // store gets the upstream `-1` suffix, never an overwrite). A /new
    // first, then the external file imported twice.
    let r = rpc_cmd(&mut stdin, &sink, "ns2", "new_session", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    let ext_dir = tmp.join("external");
    std::fs::create_dir_all(&ext_dir).unwrap();
    let ext_file = ext_dir.join("exp.jsonl");
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "e3",
        "export_jsonl",
        &json!({ "outputPath": ext_file.to_string_lossy() }),
    );
    assert_eq!(r["success"], true, "{r}");

    let before: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "i2",
        "import_session",
        &json!({ "path": ext_file.to_string_lossy() }),
    );
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(
        canon(std::path::Path::new(
            r["data"]["sessionFile"].as_str().unwrap()
        )),
        canon(&tmp.join("exp-1.jsonl")),
        "the store's exp.jsonl exists → the copy is name-suffixed, never an overwrite: {r}"
    );
    let after: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !before.contains(n))
        .collect();
    assert_eq!(
        after,
        vec!["exp-1.jsonl"],
        "exactly the suffixed copy: {after:?}"
    );

    // The usage error: no path argument.
    let r = rpc_cmd(&mut stdin, &sink, "i3", "import_session", &json!({}));
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(r["error"], "Usage: /import <path.jsonl>", "{r}");

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5: /import validation — the corrupt and truncated fixture files
/// (tests/fixtures/session-import) fail with the typed, actionable error
/// naming the file + the problem, and the store stays UNCHANGED (no
/// partial import; upstream parity: copy → open, a failed open drops
/// the copy, so no stray file).
#[test]
fn e5s5_rpc_import_rejects_corrupt_files() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-corrupt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // The fixtures live in the repo (tests/fixtures/session-import).
    let fixture_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/session-import");
    let corrupt = fixture_dir.join("corrupt-line.jsonl");
    let truncated = fixture_dir.join("truncated-chain.jsonl");

    // Corrupt JSON line: the error names the file + the line + the problem.
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "i1",
        "import_session",
        &json!({ "path": corrupt.to_string_lossy() }),
    );
    assert_eq!(r["success"], false, "{r}");
    let err = r["error"].as_str().unwrap().to_string();
    assert!(err.contains("corrupt-line.jsonl"), "the file: {err}");
    assert!(err.contains("not valid JSON"), "the problem: {err}");
    assert!(err.contains("line 3"), "the line: {err}");

    // The truncated chain: the missing parent id is named.
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "i2",
        "import_session",
        &json!({ "path": truncated.to_string_lossy() }),
    );
    assert_eq!(r["success"], false, "{r}");
    let err = r["error"].as_str().unwrap().to_string();
    assert!(err.contains("unknown parent"), "the problem: {err}");
    assert!(err.contains("missing999"), "the missing id: {err}");

    // A missing file: the typed not-found error.
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "i3",
        "import_session",
        &json!({"path":"nope.jsonl"}),
    );
    assert_eq!(r["success"], false, "{r}");
    assert!(
        r["error"]
            .as_str()
            .unwrap()
            .contains("Session file not found"),
        "{r}"
    );

    // The store is unchanged: the session is still the original file, and
    // NO copy of the corrupt/truncated files landed in the store dir.
    let r = rpc_cmd(&mut stdin, &sink, "st1", "get_session_stats", &json!({}));
    assert_eq!(
        r["data"]["sessionFile"],
        session_file.to_string_lossy().into_owned(),
        "{r}"
    );
    let files: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !files
            .iter()
            .any(|f| f.starts_with("corrupt-line") || f.starts_with("truncated")),
        "no stray copy in the store: {files:?}"
    );

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5: /import accepts v1/v2 session files — upstream auto-migrates
/// them to v3 on load (session-format.md: "existing sessions are
/// automatically migrated to the current version (v3) when loaded"). The
/// load rewrites the imported copy to v3 in place (upstream
/// `_loadEntries`), the source file is never touched, and the imported
/// session is resumable (a turn appends to the migrated file).
#[test]
fn e5s5_rpc_import_old_versions() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-oldver-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    let fixture_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/session-import");

    // v1: no version in the header, no id/parentId, a compaction with
    // firstKeptEntryIndex — the import migrates to v3.
    let v1_src = fixture_dir.join("v1-linear.jsonl");
    let v1_before = std::fs::read_to_string(&v1_src).unwrap();
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "v1",
        "import_session",
        &json!({"path": v1_src.to_string_lossy()}),
    );
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(
        r["data"]["sessionId"], "oldv1sess001",
        "the source's id: {r}"
    );
    let v1_file = r["data"]["sessionFile"].as_str().unwrap().to_string();
    assert_eq!(
        canon(std::path::Path::new(&v1_file)),
        canon(&tmp.join("v1-linear.jsonl")),
        "{r}"
    );
    // The store copy is v3 on disk (the load rewrites a migrated file).
    let v1_raw = std::fs::read_to_string(&v1_file).unwrap();
    let v1_lines: Vec<Value> = v1_raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(v1_lines[0]["version"], 3, "migrated to v3: {v1_raw}");
    assert_eq!(
        v1_lines[1]["id"].as_str().unwrap().len(),
        8,
        "ids assigned: {v1_raw}"
    );
    assert!(
        v1_lines[1]["parentId"].is_null(),
        "first entry is root: {v1_raw}"
    );
    assert_eq!(
        v1_lines[2]["parentId"], v1_lines[1]["id"],
        "chained: {v1_raw}"
    );
    // The compaction's file position (2 = the assistant, header = 0) is
    // mapped to that entry's id; the index itself is gone.
    let comp = &v1_lines[3];
    assert_eq!(
        comp["firstKeptEntryId"], v1_lines[2]["id"],
        "index → id: {v1_raw}"
    );
    assert!(comp.get("firstKeptEntryIndex").is_none(), "{v1_raw}");
    // Resumable: a turn appends to the migrated file.
    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"after v1 import"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| {
        v["type"] == "message_end" && v.to_string().contains("echo: after v1 import")
    });
    let v1_raw2 = std::fs::read_to_string(&v1_file).unwrap();
    assert!(v1_raw2.contains("after v1 import"), "{v1_raw2}");
    assert!(
        v1_raw2.lines().next().unwrap().contains("\"version\":3"),
        "{v1_raw2}"
    );
    // The source file is never touched (still v1 on disk).
    assert_eq!(
        std::fs::read_to_string(&v1_src).unwrap(),
        v1_before,
        "the source is not migrated in place"
    );

    // v2: the ids are kept, the hookMessage role is renamed to custom.
    let v2_src = fixture_dir.join("v2-header.jsonl");
    let v2_before = std::fs::read_to_string(&v2_src).unwrap();
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "v2",
        "import_session",
        &json!({"path": v2_src.to_string_lossy()}),
    );
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(
        r["data"]["sessionId"], "oldversion001",
        "the source's id: {r}"
    );
    let v2_file = r["data"]["sessionFile"].as_str().unwrap().to_string();
    assert_eq!(
        canon(std::path::Path::new(&v2_file)),
        canon(&tmp.join("v2-header.jsonl")),
        "{r}"
    );
    let v2_raw = std::fs::read_to_string(&v2_file).unwrap();
    let v2_lines: Vec<Value> = v2_raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(v2_lines[0]["version"], 3, "migrated to v3: {v2_raw}");
    assert_eq!(v2_lines[1]["id"], "c1", "v2 ids kept: {v2_raw}");
    assert_eq!(
        v2_lines[2]["message"]["role"], "custom",
        "hookMessage → custom: {v2_raw}"
    );
    // Resumable.
    writeln!(
        stdin,
        r#"{{"id":"p2","type":"prompt","message":"after v2 import"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| {
        v["type"] == "message_end" && v.to_string().contains("echo: after v2 import")
    });
    let v2_raw2 = std::fs::read_to_string(&v2_file).unwrap();
    assert!(v2_raw2.contains("after v2 import"), "{v2_raw2}");
    // The v2 source is untouched too.
    assert_eq!(
        std::fs::read_to_string(&v2_src).unwrap(),
        v2_before,
        "the source is not migrated in place"
    );

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S5: /share (upstream shareSession, the local part) — the artifacts
/// land in a `pi-share-*` temp dir: the share JSONL (the branch + the
/// trailing `pi.share` custom entry parented to the leaf) and the HTML
/// export (the transcript content). The v0 note (no hosted upload) is
/// carried in the response.
#[test]
fn e5s5_rpc_share_writes_the_artifacts() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-share-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"share me"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    let r = rpc_cmd(&mut stdin, &sink, "sh1", "share_session", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    let dir = r["data"]["dir"].as_str().unwrap().to_string();
    assert!(
        dir.contains("pi-share-"),
        "the upstream temp dir convention: {dir}"
    );
    assert!(
        r["data"]["note"]
            .as_str()
            .unwrap()
            .contains("no hosted share"),
        "the v0 gap is documented in the response: {r}"
    );

    // The share JSONL: header + branch + the trailing pi.share entry.
    let jsonl_path = dir.clone() + "/session.jsonl";
    let jsonl_raw = std::fs::read_to_string(&jsonl_path).unwrap();
    let lines: Vec<Value> = jsonl_raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["type"], "session");
    let trailing = lines.last().unwrap();
    assert_eq!(trailing["type"], "custom", "{jsonl_raw}");
    assert_eq!(trailing["customType"], "pi.share", "{jsonl_raw}");
    assert_eq!(
        trailing["parentId"],
        lines[lines.len() - 2]["id"],
        "parented to the leaf: {jsonl_raw}"
    );
    assert!(
        trailing["data"].get("systemPrompt").is_some(),
        "the viewer metadata: {jsonl_raw}"
    );
    assert!(
        trailing["data"].get("tools").is_some(),
        "the viewer metadata: {jsonl_raw}"
    );
    // The transcript content survived.
    assert!(jsonl_raw.contains("share me"), "{jsonl_raw}");

    // The HTML: the transcript content + the structure.
    let html_path = format!("{dir}/session.html");
    let html = std::fs::read_to_string(&html_path).unwrap();
    assert!(html.contains("share me"), "transcript in the HTML: {html}");
    assert!(html.contains("class=\"message user\""), "{html}");

    // The session file itself is untouched (no pi.share entry in it).
    assert!(
        !std::fs::read_to_string(&session_file)
            .unwrap()
            .contains("pi.share"),
        "the share entry is export-only, not persisted"
    );

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::remove_dir_all(&dir);
}

/// E5S5: /bug (upstream reportBug, the local part) — the paste-ready
/// report file in the cwd with the expected fields (version, model,
/// session identity + stats, the hint, the transcript, the diagnostics
/// section) + the `pi.bug-report` record entry in the session file.
#[test]
fn e5s5_rpc_bug_report_content() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s5-bug-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let session_file = tmp.join("s.jsonl");

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &session_file.to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    writeln!(
        stdin,
        r#"{{"id":"p1","type":"prompt","message":"hello bug"}}"#
    )
    .unwrap();
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");
    let session_id = header_of(&session_file)["id"].as_str().unwrap().to_string();

    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "b1",
        "bug_report",
        &json!({"hint":"the tree view broke"}),
    );
    assert_eq!(r["success"], true, "{r}");
    let report_path = r["data"]["path"].as_str().unwrap().to_string();
    let report_id = r["data"]["id"].as_str().unwrap().to_string();
    assert!(
        report_path.ends_with(&format!("pi-bug-report-{report_id}.md")),
        "{r}"
    );
    assert!(
        canon(std::path::Path::new(&report_path)).starts_with(canon(&tmp)),
        "in the cwd: {r}"
    );

    let report = std::fs::read_to_string(&report_path).unwrap();
    // The expected fields (upstream collectBugReportMetadata shape).
    assert!(report.contains("# pi-rust bug report"), "{report}");
    assert!(
        report.contains(&format!("- Report ID: {report_id}")),
        "{report}"
    );
    assert!(
        report.contains(&format!("- pi-rust version: {}", env!("CARGO_PKG_VERSION"))),
        "the version: {report}"
    );
    assert!(report.contains("- provider: fake"), "the model: {report}");
    assert!(report.contains("- model: fake"), "the model: {report}");
    assert!(report.contains("- thinking level: "), "{report}");
    assert!(
        report.contains(&format!("- id: {session_id}")),
        "the session: {report}"
    );
    assert!(
        report.contains(&format!("- file: {}", session_file.to_string_lossy())),
        "the session file: {report}"
    );
    assert!(report.contains("- messages: 2"), "the stats: {report}");
    assert!(
        report.contains("## Diagnostics"),
        "the diagnostics: {report}"
    );
    assert!(report.contains("(none)"), "no failed turns: {report}");
    // The hint (the user's steps) + the transcript.
    assert!(report.contains("## Description"), "{report}");
    assert!(report.contains("the tree view broke"), "the hint: {report}");
    assert!(report.contains("hello bug"), "the transcript: {report}");
    assert!(
        report.contains("echo: hello bug"),
        "the transcript: {report}"
    );

    // The session record entry (upstream recordInSession).
    let session_raw = std::fs::read_to_string(&session_file).unwrap();
    assert!(
        session_raw.contains("pi.bug-report"),
        "the record entry persisted: {session_raw}"
    );
    let record: Vec<Value> = session_raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|e: &Value| e.get("customType").and_then(Value::as_str) == Some("pi.bug-report"))
        .collect();
    assert_eq!(record.len(), 1, "{session_raw}");
    assert_eq!(record[0]["data"]["id"], report_id, "{record:?}");
    assert_eq!(record[0]["data"]["delivery"], "file", "{record:?}");
    assert_eq!(
        record[0]["data"]["hint"], "the tree view broke",
        "{record:?}"
    );

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

// ============================================================================
// WP10 / E5S3 — the full RPC command surface (upstream rpc-commands.md
// v1.6.0: 33 commands). Test (1): every documented command is accepted —
// no `Unknown command` (typed errors for the not-in-v0 capabilities are
// the documented, upstream-shaped outcome, never a silent success).
// Test (2): the UNMODIFIED upstream RpcClient drives every command.
// ============================================================================

/// The binding list — upstream rpc-commands.md v1.6.0, doc order (the
/// mirror of src/cli.rs `RPC_COMMANDS`; the wire tests own their own copy).
const E5S3_COMMANDS: [&str; 33] = [
    "prompt",
    "steer",
    "follow_up",
    "abort",
    "clear_queue",
    "new_session",
    "get_state",
    "get_messages",
    "set_model",
    "cycle_model",
    "get_available_models",
    "set_thinking_level",
    "cycle_thinking_level",
    "get_available_thinking_levels",
    "set_steering_mode",
    "set_follow_up_mode",
    "compact",
    "set_auto_compaction",
    "set_auto_retry",
    "abort_retry",
    "bash",
    "abort_bash",
    "get_session_stats",
    "export_html",
    "switch_session",
    "fork",
    "clone",
    "get_fork_messages",
    "get_entries",
    "get_tree",
    "get_last_assistant_text",
    "set_session_name",
    "get_commands",
];

/// (WP10-1) Every one of the 33 documented commands gets a response whose
/// `command` echo matches and whose error (if any) is NOT `Unknown command`
/// — the typed errors (set_auto_retry/abort_retry: no agent-level retry in
/// v0) are the documented outcome, recognized commands all the way.
#[test]
fn e5s3_all_33_commands_no_unknown_command() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let session_file = tmp.join("s.jsonl");
    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            agent.to_str().unwrap(),
            "--session-file",
            session_file.to_str().unwrap(),
        ],
        &[],
    );
    let sink: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let pump_h = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // The command payloads — one per documented command, in doc order.
    // The run-triggering ones (prompt/steer/follow_up) are sent in a second
    // wave so the session commands see a settled agent.
    // Wave 1: everything except prompt/steer/follow_up + the session
    // mutators that need entries (fork/clone/switch_session/new_session).
    let wave1: &[(&str, Value)] = &[
        ("get_state", json!({})),
        ("get_messages", json!({})),
        (
            "set_model",
            json!({"provider": "openai", "modelId": "no-such-model"}),
        ),
        ("cycle_model", json!({})),
        ("get_available_models", json!({})),
        ("set_thinking_level", json!({"level": "high"})),
        ("cycle_thinking_level", json!({})),
        ("get_available_thinking_levels", json!({})),
        ("set_steering_mode", json!({"mode": "all"})),
        ("set_follow_up_mode", json!({"mode": "one-at-a-time"})),
        ("compact", json!({})),
        ("set_auto_compaction", json!({"enabled": true})),
        ("set_auto_retry", json!({"enabled": true})),
        ("abort_retry", json!({})),
        ("abort", json!({})),
        ("bash", json!({"command": "echo e5s3-raw"})),
        ("abort_bash", json!({})),
        ("get_session_stats", json!({})),
        ("export_html", json!({})),
        ("get_fork_messages", json!({})),
        ("get_entries", json!({})),
        ("get_tree", json!({})),
        ("get_last_assistant_text", json!({})),
        ("set_session_name", json!({"name": "e5s3-raw"})),
        ("get_commands", json!({})),
        ("clear_queue", json!({})),
    ];
    for (i, (cmd, extra)) in wave1.iter().enumerate() {
        let id = format!("w1_{i}");
        let mut v = extra.clone();
        v["id"] = json!(id);
        v["type"] = json!(cmd);
        writeln!(stdin, "{v}").unwrap();
    }
    // Collect every wave-1 response; assert echoes + no Unknown command.
    let mut seen: Vec<String> = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while seen.len() < wave1.len() {
        for l in lines_json(&sink) {
            if l.get("type").and_then(Value::as_str) != Some("response") {
                continue;
            }
            let id = l
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if id.starts_with("w1_") && !seen.contains(&id) {
                let cmd = l.get("command").and_then(Value::as_str).unwrap_or_default();
                assert!(!cmd.is_empty(), "response without a command echo: {l}");
                if let Some(err) = l.get("error").and_then(Value::as_str) {
                    assert!(
                        !err.contains("Unknown command"),
                        "{cmd} answered Unknown command: {err}"
                    );
                }
                seen.push(id);
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timeout; got {seen:?} of {}",
            wave1.len()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // Spot-checks on the wave-1 payloads.
    let resp = |id: &str| -> Value {
        lines_json(&sink)
            .into_iter()
            .find(|l| l.get("id").and_then(Value::as_str) == Some(id))
            .unwrap_or_else(|| panic!("no response {id}"))
    };
    let bash = resp("w1_15");
    assert_eq!(bash["success"], true, "{bash}");
    assert!(
        bash["data"]["output"]
            .as_str()
            .unwrap()
            .contains("e5s3-raw"),
        "{bash}"
    );
    assert_eq!(bash["data"]["exitCode"], 0, "{bash}");
    let no_such = resp("w1_2");
    assert_eq!(no_such["success"], false, "{no_such}");
    // The not-in-v0 capabilities answer the documented typed errors.
    assert_eq!(resp("w1_12")["success"], false, "set_auto_retry");
    assert!(
        resp("w1_12")["error"]
            .as_str()
            .unwrap()
            .contains("not supported in v0"),
        "{:?}",
        resp("w1_12")
    );
    assert_eq!(resp("w1_13")["success"], false, "abort_retry");
    // set_auto_retry before bash: indices — w1_12 = set_auto_retry, w1_13 = abort_retry.

    // Wave 2: the run-triggering commands + the session mutators (a settled
    // agent between each run).
    let settles = || {
        lines_json(&sink)
            .iter()
            .filter(|l| l.get("type").and_then(Value::as_str) == Some("agent_settled"))
            .count()
    };
    let wait_settled = |n: usize| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while settles() < n {
            assert!(
                std::time::Instant::now() < deadline,
                "timeout waiting for agent_settled #{n}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    let base_settles = settles();
    writeln!(
        stdin,
        r#"{{"id":"w2_prompt","type":"prompt","message":"e5s3 raw prompt"}}"#
    )
    .unwrap();
    let r = wait_for(&sink, "id", |v| v["id"] == json!("w2_prompt"));
    assert_eq!(r["data"]["disposition"], "started", "{r}");
    wait_settled(base_settles + 1);
    // steer + follow_up queue (the v0 deviation: sequential runs, not
    // mid-turn delivery) — each settles as its own run.
    writeln!(
        stdin,
        r#"{{"id":"w2_steer","type":"steer","message":"steer one"}}"#
    )
    .unwrap();
    let r = wait_for(&sink, "id", |v| v["id"] == json!("w2_steer"));
    assert_eq!(r["data"]["disposition"], "queued", "{r}");
    wait_settled(base_settles + 2);
    writeln!(
        stdin,
        r#"{{"id":"w2_follow","type":"follow_up","message":"follow one"}}"#
    )
    .unwrap();
    let r = wait_for(&sink, "id", |v| v["id"] == json!("w2_follow"));
    assert_eq!(r["data"]["disposition"], "queued", "{r}");
    wait_settled(base_settles + 3);
    // The session mutators (idle agent, entries present). A FRESH
    // get_fork_messages (wave 1 ran before any prompt — empty then).
    writeln!(
        stdin,
        r#"{{"id":"w2_forkmsgs","type":"get_fork_messages"}}"#
    )
    .unwrap();
    let fork_msgs = wait_for(&sink, "id", |v| v["id"] == json!("w2_forkmsgs"));
    let msgs = fork_msgs["data"]["messages"].as_array().unwrap();
    assert!(!msgs.is_empty(), "fork messages after prompts: {fork_msgs}");
    let entry_id = msgs[0]["entryId"].as_str().unwrap().to_string();
    writeln!(stdin, r#"{{"id":"w2_clone","type":"clone"}}"#).unwrap();
    let r = wait_for(&sink, "id", |v| v["id"] == json!("w2_clone"));
    assert_eq!(
        r,
        json!({"id":"w2_clone","type":"response","command":"clone","success":true,"data":{"cancelled":false}}),
        "{r}"
    );
    writeln!(
        stdin,
        r#"{{"id":"w2_fork","type":"fork","entryId":"{entry_id}"}}"#
    )
    .unwrap();
    let r = wait_for(&sink, "id", |v| v["id"] == json!("w2_fork"));
    assert_eq!(r["success"], true, "{r}");
    assert!(r["data"]["text"].is_string(), "{r}");
    assert_eq!(r["data"]["cancelled"], false, "{r}");
    // Build with json!, not raw interpolation: a Windows session path carries
    // backslashes, which are invalid JSON escapes. The raw form made the
    // server answer a parse error (id null) and this wait_for stall to its
    // deadline — the Windows CI failure. json! escapes the path correctly.
    let line = json!({"id":"w2_switch","type":"switch_session","sessionPath": session_file.display().to_string()});
    writeln!(stdin, "{line}").unwrap();
    let r = wait_for(&sink, "id", |v| v["id"] == json!("w2_switch"));
    assert_eq!(r["success"], true, "switch_session back: {r}");
    assert_eq!(r["data"]["cancelled"], false, "{r}");
    writeln!(stdin, r#"{{"id":"w2_new","type":"new_session"}}"#).unwrap();
    let r = wait_for(&sink, "id", |v| v["id"] == json!("w2_new"));
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(r["data"]["cancelled"], false, "{r}");
    // prompt again in the fresh session + the last three commands.
    writeln!(
        stdin,
        r#"{{"id":"w2_prompt2","type":"prompt","message":"fresh"}}"#
    )
    .unwrap();
    let r = wait_for(&sink, "id", |v| v["id"] == json!("w2_prompt2"));
    assert_eq!(r["data"]["disposition"], "started", "{r}");
    wait_settled(base_settles + 4);

    // The full-list guarantee: every documented command answered, none
    // `Unknown command` (the wave-2 ones are checked here).
    for (id, cmd) in [
        ("w2_prompt", "prompt"),
        ("w2_steer", "steer"),
        ("w2_follow", "follow_up"),
        ("w2_clone", "clone"),
        ("w2_fork", "fork"),
        ("w2_switch", "switch_session"),
        ("w2_new", "new_session"),
        ("w2_prompt2", "prompt"),
    ] {
        let r = resp(id);
        assert_eq!(r["command"], json!(cmd), "{id}");
        if let Some(err) = r.get("error").and_then(Value::as_str) {
            assert!(!err.contains("Unknown command"), "{cmd}: {err}");
        }
    }
    assert_eq!(E5S3_COMMANDS.len(), 33);
    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0));
    let _ = pump_h.join();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// (WP10-2) The UNMODIFIED upstream RpcClient (pinned dist) drives EVERY
/// documented command against the pi-rust binary: a mock OpenAI provider
/// (chat/completions SSE, routed via OPENAI_BASE_URL) + `keepRecentTokens:
/// 1` settings (so the session is compactable with two prompts).
/// Per-command assertions run inside the script (it owns the typed
/// client); the two retry commands use the client's own `send` (their
/// public wrappers do not surface the typed error — upstream client
/// design).
#[test]
fn e5s3_upstream_rpc_client_drives_all_commands() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s3-client-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // keepRecentTokens=1: two prompts make the session compactable.
    std::fs::write(
        agent.join("settings.json"),
        r#"{"compaction":{"keepRecentTokens":1}}"#,
    )
    .unwrap();

    let script = r#"
import http from "node:http";
import fs from "node:fs";
import { pathToFileURL } from "node:url";
// Windows: a raw absolute path is not a valid ESM specifier — node reads
// `D:\...` as the protocol `d:` and throws ERR_UNSUPPORTED_ESM_URL_SCHEME.
// The file:// URL form imports on every platform.
const { RpcClient } = await import(pathToFileURL(process.env.UPSTREAM_INDEX).href);

// The mock provider: one fixed text turn per request (chat/completions
// SSE — the wire the pi-rust openai driver speaks for the catalog models;
// routed via OPENAI_BASE_URL).
const server = http.createServer((sreq, sres) => {
	let body = "";
	sreq.on("data", (d) => (body += d));
	sreq.on("end", () => {
		sres.writeHead(200, { "content-type": "text/event-stream" });
		sres.end(
			[
				'data: {"choices":[{"delta":{"role":"assistant","content":"mock-turn"}}]}',
				'data: {"choices":[{"delta":{},"finish_reason":"stop"}]}',
				"data: [DONE]",
			].join("\n\n") + "\n\n",
		);
	});
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const base = `http://127.0.0.1:${server.address().port}`;

const results = [];
const check = async (name, fn) => {
	try { results.push({ name, ok: true, detail: (await fn()) ?? null }); }
	catch (e) { results.push({ name, ok: false, detail: String((e && e.message) || e) }); }
};

const agentDir = process.argv[process.argv.length - 2];
const sessionFile = process.argv[process.argv.length - 1];
const client = new RpcClient({
	cliPath: process.env.SHIM,
	args: ["--provider", "openai", "--model", "gpt-4o", "--agent-dir", agentDir, "--session-file", sessionFile],
	cwd: process.cwd(),
	env: { ...process.env, PI_RUST_BIN: process.env.PI_RUST_BIN, OPENAI_API_KEY: "e2e-key", OPENAI_BASE_URL: base },
});
await client.start();
let state0 = null;
try {
	await check("prompt", async () => {
		const d = await client.prompt("hello e5s3");
		if (d !== "started") throw new Error(`disposition ${d}`);
		await client.waitForIdle(30000);
		return d;
	});
	await check("get_state", async () => {
		const s = await client.getState();
		for (const k of ["thinkingLevel", "isStreaming", "isCompacting", "steeringMode", "followUpMode",
			"sessionId", "autoCompactionEnabled", "messageCount", "pendingMessageCount"]) {
			if (!(k in s)) throw new Error(`missing ${k}: ${JSON.stringify(s)}`);
		}
		if (!s.model || !s.model.provider || !s.model.id) throw new Error(`model: ${JSON.stringify(s.model)}`);
		if (!s.sessionFile) throw new Error("sessionFile");
		if (s.isStreaming !== false) throw new Error(`isStreaming ${s.isStreaming}`);
		if (s.messageCount < 2) throw new Error(`messageCount ${s.messageCount}`);
		state0 = s;
		return { sessionId: s.sessionId, sessionFile: s.sessionFile };
	});
	await check("get_messages", async () => {
		const msgs = await client.getMessages();
		if (!Array.isArray(msgs) || msgs.length < 2) throw new Error(JSON.stringify(msgs).slice(0, 200));
		return msgs.length;
	});
	await check("get_available_models", async () => {
		const models = await client.getAvailableModels();
		if (!Array.isArray(models) || models.length === 0) throw new Error("empty models");
		const m = models[0];
		for (const k of ["id", "name", "api", "provider", "reasoning", "input", "contextWindow", "maxTokens", "cost"]) {
			if (!(k in m)) throw new Error(`Model object missing ${k}: ${JSON.stringify(m).slice(0, 200)}`);
		}
		return models.length;
	});
	await check("set_model", async () => {
		const m = await client.setModel("openai", "gpt-4o-mini");
		if (m.provider !== "openai" || m.id !== "gpt-4o-mini") throw new Error(JSON.stringify(m));
		const back = await client.setModel("openai", "gpt-4o");
		if (back.id !== "gpt-4o") throw new Error(JSON.stringify(back));
		// The unknown model is the upstream typed error.
		let err = null;
		try { await client.setModel("openai", "no-such-model"); } catch (e) { err = e; }
		if (!err || !err.message.startsWith("Model not found: openai/no-such-model")) throw new Error(`unknown model: ${err}`);
		return m;
	});
	await check("cycle_model", async () => {
		// The next model in the registry order (the same list get_available_models returns).
		const models = await client.getAvailableModels();
		const idx = models.findIndex((m) => m.provider === "openai" && m.id === "gpt-4o");
		if (idx < 0 || idx + 1 >= models.length) throw new Error("current model not cycleable");
		const next = models[idx + 1];
		const r = await client.cycleModel();
		if (!r) throw new Error("null data");
		if (r.model.provider !== next.provider || r.model.id !== next.id) {
			throw new Error(`expected ${next.provider}/${next.id}, got ${JSON.stringify(r.model)}`);
		}
		if (r.isScoped !== false) throw new Error(`isScoped ${r.isScoped}`);
		if (typeof r.thinkingLevel !== "string") throw new Error(`thinkingLevel ${r.thinkingLevel}`);
		await client.setModel("openai", "gpt-4o");
		return r.model;
	});
	await check("get_available_thinking_levels", async () => {
		const levels = await client.getAvailableThinkingLevels();
		if (!Array.isArray(levels) || levels.length === 0) throw new Error(JSON.stringify(levels));
		return levels;
	});
	await check("set_thinking_level", async () => {
		await client.setThinkingLevel("high");
		const s = await client.getState();
		const levels = await client.getAvailableThinkingLevels();
		// The level clamps to the model's capabilities — it must be one of them.
		if (!levels.includes(s.thinkingLevel)) throw new Error(`${s.thinkingLevel} not in ${JSON.stringify(levels)}`);
		return { levels, current: s.thinkingLevel };
	});
	await check("cycle_thinking_level", async () => {
		const levels = await client.getAvailableThinkingLevels();
		const r = await client.cycleThinkingLevel();
		if (levels.length <= 1) {
			if (r !== null) throw new Error(`expected null for ${JSON.stringify(levels)}, got ${JSON.stringify(r)}`);
			return null;
		}
		if (!r || !levels.includes(r.level)) throw new Error(JSON.stringify(r));
		return r;
	});
	await check("set_steering_mode", async () => {
		await client.setSteeringMode("all");
		const s = await client.getState();
		if (s.steeringMode !== "all") throw new Error(JSON.stringify(s.steeringMode));
		await client.setSteeringMode("one-at-a-time");
		const s2 = await client.getState();
		if (s2.steeringMode !== "one-at-a-time") throw new Error(JSON.stringify(s2.steeringMode));
		return "all";
	});
	await check("set_follow_up_mode", async () => {
		await client.setFollowUpMode("all");
		const s = await client.getState();
		if (s.followUpMode !== "all") throw new Error(JSON.stringify(s.followUpMode));
		await client.setFollowUpMode("one-at-a-time");
		return "all";
	});
	await check("set_auto_compaction", async () => {
		await client.setAutoCompaction(false);
		let s = await client.getState();
		if (s.autoCompactionEnabled !== false) throw new Error("off not reflected");
		await client.setAutoCompaction(true);
		s = await client.getState();
		if (s.autoCompactionEnabled !== true) throw new Error("on not reflected");
		return true;
	});
	// The two retry commands: the upstream client's public wrappers do not
	// surface the typed error (no getData) — the wire shape is checked via
	// the client's own send (runtime-accessible; the file is unmodified).
	await check("set_auto_retry (typed error)", async () => {
		const r = await client.send({ type: "set_auto_retry", enabled: true });
		if (r.success !== false || !r.error || !r.error.includes("not supported in v0")) throw new Error(JSON.stringify(r));
		return r.error;
	});
	await check("abort_retry (typed error)", async () => {
		const r = await client.send({ type: "abort_retry" });
		if (r.success !== false || !r.error) throw new Error(JSON.stringify(r));
		return r.error;
	});
	await check("bash", async () => {
		const r = await client.bash("echo e5s3-client");
		if (!r.output.includes("e5s3-client")) throw new Error(JSON.stringify(r));
		if (r.exitCode !== 0) throw new Error(`exitCode ${r.exitCode}`);
		if (r.cancelled !== false || r.truncated !== false) throw new Error(JSON.stringify(r));
		return r;
	});
	await check("abort_bash", async () => {
		await client.abortBash();
		return "ok";
	});
	await check("abort (idle)", async () => {
		await client.abort();
		return "ok";
	});
	await check("get_session_stats", async () => {
		const s = await client.getSessionStats();
		for (const k of ["sessionFile", "sessionId", "userMessages", "assistantMessages", "toolCalls",
			"toolResults", "totalMessages", "tokens", "cost"]) {
			if (!(k in s)) throw new Error(`missing ${k}: ${JSON.stringify(s).slice(0, 200)}`);
		}
		if (s.userMessages < 1 || s.assistantMessages < 1) throw new Error(JSON.stringify(s));
		return s.totalMessages;
	});
	await check("export_html", async () => {
		const r = await client.exportHtml();
		if (!r.path || !fs.existsSync(r.path)) throw new Error(JSON.stringify(r));
		return r.path;
	});
	// compact: a second prompt makes the session compactable (keep=1).
	await check("compact", async () => {
		await client.prompt("second prompt for compaction");
		await client.waitForIdle(30000);
		const r = await client.compact("focus on the test");
		for (const k of ["summary", "firstKeptEntryId", "tokensBefore", "estimatedTokensAfter", "details"]) {
			if (!(k in r)) throw new Error(`missing ${k}: ${JSON.stringify(r).slice(0, 200)}`);
		}
		if (typeof r.summary !== "string" || !r.summary) throw new Error(JSON.stringify(r).slice(0, 200));
		// The second compact is the upstream typed error.
		let err = null;
		try { await client.compact(); } catch (e) { err = e; }
		if (!err || err.message !== "Already compacted") throw new Error(`second compact: ${err}`);
		return r;
	});
	await check("get_entries", async () => {
		const r = await client.getEntries();
		if (!Array.isArray(r.entries) || r.entries.length === 0) throw new Error(JSON.stringify(r).slice(0, 200));
		if (!r.leafId) throw new Error("leafId");
		const last = r.entries[r.entries.length - 1].id;
		const after = await client.getEntries(last);
		if (after.entries.length !== 0) throw new Error(JSON.stringify(after).slice(0, 200));
		let err = null;
		try { await client.getEntries("no-such-entry"); } catch (e) { err = e; }
		if (!err || err.message !== "Entry not found: no-such-entry") throw new Error(`bogus since: ${err}`);
		return r.entries.length;
	});
	await check("get_tree", async () => {
		const r = await client.getTree();
		if (!Array.isArray(r.tree) || r.tree.length === 0) throw new Error(JSON.stringify(r).slice(0, 200));
		if (!r.leafId) throw new Error("leafId");
		const node = r.tree[0];
		if (!("entry" in node) || !("children" in node)) throw new Error(JSON.stringify(node).slice(0, 200));
		return r.tree.length;
	});
	await check("get_last_assistant_text", async () => {
		const t = await client.getLastAssistantText();
		if (typeof t !== "string" || !t.includes("mock-turn")) throw new Error(JSON.stringify(t));
		return t;
	});
	await check("get_fork_messages", async () => {
		const msgs = await client.getForkMessages();
		if (!Array.isArray(msgs) || msgs.length === 0) throw new Error(JSON.stringify(msgs).slice(0, 200));
		for (const m of msgs) {
			if (!m.entryId || typeof m.text !== "string") throw new Error(JSON.stringify(m));
		}
		return msgs.length;
	});
	await check("set_session_name", async () => {
		await client.setSessionName("e5s3-client");
		const s = await client.getState();
		if (s.sessionName !== "e5s3-client") throw new Error(JSON.stringify(s.sessionName));
		return "e5s3-client";
	});
	// The queue commands: steer/follow_up queue as sequential runs (the
	// documented v0 deviation); clear_queue answers the messages still
	// pending at drain time — in the sequential queue those are typically
	// already dequeued (running), so the arrays are empty.
	await check("steer (queued)", async () => {
		const before = (await client.getState()).messageCount;
		const d = await client.prompt("busy steer test");
		if (d !== "started") throw new Error(d);
		const q = await client.steer("steer-msg-e5s3");
		if (q !== "queued") throw new Error(q);
		// The steered message runs as its own run (the v0 deviation): wait
		// for BOTH runs' messages (prompt + steered, +2 each) AND idleness —
		// a single waitForIdle would resolve on the first run and race the
		// steered run's start.
		const deadline = Date.now() + 30000;
		for (;;) {
			const s = await client.getState();
			if (!s.isStreaming && s.messageCount >= before + 4) break;
			if (Date.now() > deadline) throw new Error(`steer run did not settle: ${JSON.stringify(s)}`);
			await new Promise((r) => setTimeout(r, 100));
		}
		return q;
	});
	await check("follow_up (queued)", async () => {
		const before = (await client.getState()).messageCount;
		const d = await client.prompt("busy follow test");
		if (d !== "started") throw new Error(d);
		const q = await client.followUp("follow-msg-e5s3");
		if (q !== "queued") throw new Error(q);
		const deadline = Date.now() + 30000;
		for (;;) {
			const s = await client.getState();
			if (!s.isStreaming && s.messageCount >= before + 4) break;
			if (Date.now() > deadline) throw new Error(`follow-up run did not settle: ${JSON.stringify(s)}`);
			await new Promise((r) => setTimeout(r, 100));
		}
		return q;
	});
	await check("clear_queue", async () => {
		const c = await client.clearQueue();
		if (!Array.isArray(c.steering) || !Array.isArray(c.followUp)) throw new Error(JSON.stringify(c));
		if (c.steering.length !== 0) throw new Error(`v0 has no steering distinction: ${JSON.stringify(c)}`);
		return c;
	});
	// The session mutators (idle agent).
	await check("clone", async () => {
		const r = await client.clone();
		if (r.cancelled !== false) throw new Error(JSON.stringify(r));
		const s = await client.getState();
		if (s.sessionId === state0.sessionId) throw new Error("session did not change");
		return s.sessionId;
	});
	await check("fork", async () => {
		const msgs = await client.getForkMessages();
		if (msgs.length === 0) throw new Error("no fork messages in the clone");
		const r = await client.fork(msgs[0].entryId);
		if (r.cancelled !== false) throw new Error(JSON.stringify(r));
		if (typeof r.text !== "string" || !r.text) throw new Error(JSON.stringify(r));
		return r.text;
	});
	await check("switch_session", async () => {
		const r = await client.switchSession(state0.sessionFile);
		if (r.cancelled !== false) throw new Error(JSON.stringify(r));
		const s = await client.getState();
		if (s.sessionFile !== state0.sessionFile) throw new Error(JSON.stringify(s.sessionFile));
		if (s.messageCount < 2) throw new Error(`switched session lost its messages: ${s.messageCount}`);
		return s.sessionId;
	});
	await check("new_session", async () => {
		const r = await client.newSession();
		if (r.cancelled !== false) throw new Error(JSON.stringify(r));
		const s = await client.getState();
		if (s.sessionId === state0.sessionId) throw new Error("session did not change");
		if (s.messageCount !== 0) throw new Error(`fresh session not empty: ${s.messageCount}`);
		return s.sessionId;
	});
	await check("get_commands", async () => {
		const cmds = await client.getCommands();
		if (!Array.isArray(cmds)) throw new Error("not an array");
		for (const c of cmds) {
			if (!c.name || !["extension", "prompt", "skill"].includes(c.source) || !c.sourceInfo) {
				throw new Error(JSON.stringify(c));
			}
		}
		return cmds.length;
	});
} catch (e) {
	results.push({ name: "FATAL", ok: false, detail: String((e && e.stack) || e) });
}
const failed = results.filter((r) => !r.ok);
console.log(JSON.stringify({ ok: failed.length === 0, count: results.length, failed }));
try { await client.stop(); } catch { /* already down */ }
server.close();
process.exit(failed.length === 0 ? 0 : 1);
"#;
    let script_path = tmp.join("drive.mjs");
    std::fs::write(&script_path, script).unwrap();
    let out = Command::new("node")
        .current_dir(&tmp)
        .env(
            "SHIM",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/rpc-shim.mjs"),
        )
        .env("PI_RUST_BIN", env!("CARGO_BIN_EXE_pi-rust"))
        .env(
            "UPSTREAM_INDEX",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/upstream/packages/coding-agent/dist/index.js"
            ),
        )
        .arg(&script_path)
        .arg(agent.to_str().unwrap())
        .arg(tmp.join("s.jsonl").to_str().unwrap())
        .output()
        .expect("running node");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let v: Value = serde_json::from_str(stdout.trim().lines().last().unwrap_or("{}"))
        .unwrap_or_else(|e| panic!("bad stdout {stdout:?}: {e}\nstderr: {stderr}"));
    assert_eq!(
        out.status.code(),
        Some(0),
        "failed commands: {}\nstderr: {stderr}",
        v["failed"]
    );
    let count = v["count"].as_u64().unwrap_or(0);
    // One check per documented command (33) — every command driven.
    assert_eq!(count, 33, "expected 33 per-command results: {v}");
    assert_eq!(v["ok"], true, "failed commands: {}", v["failed"]);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Windows CI regression (WP10): the drive scripts ESM-import the upstream
/// index by filesystem path. A raw Windows path (`D:\...`) is not a valid
/// ESM specifier — node reads it as the protocol `d:` and throws
/// ERR_UNSUPPORTED_ESM_URL_SCHEME — so the import is converted with
/// `pathToFileURL` to a `file://` URL, which imports on every platform.
/// Node rejects a raw drive-letter specifier on linux too, so both halves
/// of the fix are pinned here.
#[test]
fn e5s3_upstream_index_imports_via_file_url() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s3-fileurl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let fixture = tmp.join("mod.mjs");
    std::fs::write(&fixture, "export const tag = \"e5s3\";\n").unwrap();
    let script = tmp.join("check.mjs");
    std::fs::write(
        &script,
        r#"
import { pathToFileURL } from "node:url";
// the conversion the drive scripts use — must import cleanly
const m = await import(pathToFileURL(process.argv[2]).href);
if (m.tag !== "e5s3") {
    console.error("bad tag");
    process.exit(1);
}
// the old raw form — a windows drive-letter path must be rejected
try {
    await import("D:/pi-rust/upstream/packages/coding-agent/dist/index.js");
    console.error("raw windows specifier unexpectedly imported");
    process.exit(1);
} catch (e) {
    if (e.code !== "ERR_UNSUPPORTED_ESM_URL_SCHEME") {
        console.error("unexpected error: " + e.code);
        process.exit(1);
    }
}
console.log("ok");
"#,
    )
    .unwrap();
    let out = Command::new("node")
        .arg(&script)
        .arg(&fixture)
        .output()
        .expect("running node");
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
}

/// Windows CI regression (WP10): the w2_switch command built its JSON line
/// by raw interpolation of the session path. A Windows path carries
/// backslashes (`C:\Users\...`), which are invalid JSON escapes — the server
/// answered a parse error (id null) and the test's wait_for stalled to its
/// 60 s deadline. Building the line with json! escapes the path. Backslashes
/// are ordinary characters on linux, so the escaping problem reproduces here:
/// the json! form must be valid JSON and round-trip the path, while the old
/// raw-interpolation form must be invalid.
#[test]
fn e5s3_rpc_switch_session_line_escapes_windows_paths() {
    let win_path = r"C:\Users\runner\AppData\Local\Temp\pi-rust-e5s3-4264\s.jsonl";
    // the fixed construction (json!) — valid JSON, path round-trips exactly
    let line =
        json!({"id":"w2_switch","type":"switch_session","sessionPath": win_path}).to_string();
    let v: Value = serde_json::from_str(&line).expect("json! line must be valid JSON");
    assert_eq!(v["sessionPath"], json!(win_path));
    // the old raw-interpolation form is invalid JSON for such a path
    let raw = format!(
        r#"{{"id":"w2_switch","type":"switch_session","sessionPath":"{}"}}"#,
        win_path
    );
    assert!(
        serde_json::from_str::<Value>(&raw).is_err(),
        "raw interpolation of a backslash path must be invalid JSON"
    );
}

/// E5S3 bug round 1 (finding 1): steer/follow_up answered
/// `success:true {"disposition":"queued"}` and silently dropped the
/// message when the agent loop was dead — any failed run (e.g. a provider
/// 5xx) takes the loop's done sender, while the RPC loop stays alive on
/// stdin. They now share the prompt/clear_queue/compact liveness gate:
/// the typed "Agent is not running" refusal, never a silent success.
#[test]
fn e5s3_rpc_steer_follow_up_refused_when_agent_loop_dead() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s3-steer-dead-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // The 500 mock: send_with_retry retries once, so serve up to 4
    // connections (the same setup as the E5S5 stuck-flag test).
    let body = r#"{"error":{"message":"boom"}}"#;
    let resp = format!(
        "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    let (base, _server) = slow_sse_mock(0, resp, 4);

    let mut child = spawn_rpc(
        &tmp,
        &[
            "--provider",
            "openai",
            "--model",
            "gpt-4o-mini",
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[("OPENAI_API_KEY", "e2e-key"), ("OPENAI_BASE_URL", &base)],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // The errored run exits the agent loop (the done sender is taken on
    // exit) — the RPC loop stays alive on stdin.
    let r = rpc_cmd(
        &mut stdin,
        &sink,
        "p1",
        "prompt",
        &json!({"message":"boom please"}),
    );
    assert_eq!(r["success"], true, "{r}");
    wait_for(&sink, "type", |v| v["type"] == "agent_settled");

    // steer/follow_up into the dead loop: the typed refusal — the old
    // answer was success + {"disposition":"queued"} with the message gone.
    for (id, cmd) in [("s1", "steer"), ("f1", "follow_up")] {
        let r = rpc_cmd(
            &mut stdin,
            &sink,
            id,
            cmd,
            &json!({"message":"into the void"}),
        );
        assert_eq!(r["success"], false, "{cmd} must not report success: {r}");
        assert_eq!(r["error"], "Agent is not running", "{cmd}: {r}");
    }

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S3 bug round 1 (finding 2): SIGTERM was swallowed while the command
/// loop blocked inside an async handler — tokio's signal handler captures
/// the signal, and term_fut was not polled during the handler await, so a
/// hanging `bash` (the RPC arm passes no timeout) pinned the process
/// against SIGTERM/stdin-close until the handler resolved (clients had to
/// SIGKILL). The handler now races the termination future: SIGTERM during
/// a hanging bash exits 143.
#[cfg(unix)]
#[test]
fn e5s3_rpc_sigterm_during_hanging_bash_exits_143() {
    let tmp =
        std::env::temp_dir().join(format!("pi-rust-e5s3-sigterm-bash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let mut child = spawn_rpc(
        &tmp,
        &[
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // The loop is up and answering — the next handler runs inline.
    let r = rpc_cmd(&mut stdin, &sink, "st", "get_state", &json!({}));
    assert_eq!(r["success"], true, "{r}");

    // A hanging bash command: 20 s is far beyond the exit deadline below
    // (the pre-fix process ignores the SIGTERM until the command ends).
    writeln!(stdin, r#"{{"id":"b1","type":"bash","command":"sleep 20"}}"#).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500)); // the handler is pending

    // SIGTERM must exit the process even while the handler is pending.
    let pid = child.id();
    let kill = Command::new("sh")
        .args(["-c", &format!("kill -TERM {pid}")])
        .status()
        .expect("running kill");
    assert!(kill.success(), "kill -TERM failed");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    let mut exited = false;
    while std::time::Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => {
                exited = true;
                break;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(e) => panic!("try_wait: {e}"),
        }
    }
    if !exited {
        // Regression guard: do not leak the pinned process.
        let _ = child.kill();
    }
    let status = child.wait().expect("wait");
    assert_eq!(
        status.code(),
        Some(143),
        "SIGTERM during a hanging bash must exit 143"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S3 bug round 1 (finding 3): cycle_model on an extension-registered
/// active model answered `data: null` and did not cycle — upstream's
/// `getNextCycleIndex(-1, len, "forward")` returns 0 (cycle onto the
/// first), and the arm's own comment said so. It now cycles onto the first
/// registry model and answers the cycle result like the normal path.
#[test]
fn e5s3_rpc_cycle_model_from_extension_model_cycles_to_first() {
    let tmp = std::env::temp_dir().join(format!("pi-rust-e5s3-cycle-ext-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // The fixture registers the extension provider "faketest" with the
    // model "faketest/echo-1" — active from startup (the --provider check
    // verifies it against the extension list), NOT in the bundled
    // registry. models[0] of the registry is an amazon-bedrock model, so
    // the cycle target's env credentials must exist (driver build only —
    // no request is made).
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/fake-provider.ts"
    );
    let mut child = spawn_rpc(
        &tmp,
        &[
            "--extension",
            fixture,
            "--provider",
            "faketest",
            "--model",
            "faketest/echo-1",
            "--agent-dir",
            &tmp.join("agent").to_string_lossy(),
            "--session-file",
            &tmp.join("s.jsonl").to_string_lossy(),
        ],
        &[
            ("AWS_ACCESS_KEY_ID", "e2e-key"),
            ("AWS_SECRET_ACCESS_KEY", "e2e-key"),
        ],
    );
    let sink = Arc::new(Mutex::new(Vec::new()));
    let _pump = pump(&mut child, sink.clone());
    let mut stdin = child.stdin.take().unwrap();

    // The active model is the extension one (registry miss → {id, provider}).
    let r = rpc_cmd(&mut stdin, &sink, "gs1", "get_state", &json!({}));
    assert_eq!(r["data"]["model"]["provider"], "faketest", "{r}");
    assert_eq!(r["data"]["model"]["id"], "faketest/echo-1", "{r}");

    // The cycle base: the registry list get_available_models reports.
    let r = rpc_cmd(&mut stdin, &sink, "am", "get_available_models", &json!({}));
    let models = r["data"]["models"].as_array().expect("models array");
    assert!(!models.is_empty(), "{r}");
    let first = &models[0];

    // Cycle from the extension model: onto the FIRST registry model
    // (upstream getNextCycleIndex(-1, ...) → 0) — not `null`.
    let r = rpc_cmd(&mut stdin, &sink, "cm", "cycle_model", &json!({}));
    assert_eq!(r["success"], true, "{r}");
    assert!(
        !r["data"].is_null(),
        "an extension model must cycle, not answer null: {r}"
    );
    assert_eq!(r["data"]["model"]["provider"], first["provider"], "{r}");
    assert_eq!(r["data"]["model"]["id"], first["id"], "{r}");
    assert_eq!(r["data"]["isScoped"], false, "{r}");

    // The switch really happened.
    let r = rpc_cmd(&mut stdin, &sink, "gs2", "get_state", &json!({}));
    assert_eq!(r["data"]["model"]["id"], first["id"], "{r}");

    drop(stdin);
    let status = child.wait().expect("wait");
    assert_eq!(status.code(), Some(0), "EOF must exit 0");
    let _ = std::fs::remove_dir_all(&tmp);
}
