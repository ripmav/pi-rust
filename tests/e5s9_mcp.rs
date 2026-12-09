//! E5S9 v0 slice e2e (WP6): the MCP resource tools against the fixture
//! server (called, results in the transcript; declared on the RPC wire) and
//! the mcp.log lifecycle lines (upstream mcp.md + extensions/mcp/log.ts).
//!
//! The `pi mcp` CLI round-trip lives in tests/mcp_cli.rs; the `mcp_servers`
//! prompt-section RPC test and the `/mcp` TUI smoke live in tests/rpc.rs and
//! tests/tui.rs (their homes — the matrices cross-reference them).

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Parse the NDJSON event log on a run's stdout; panics on a non-JSON line.
fn event_log(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("stdout line not JSON: {l}: {e}"))
        })
        .collect()
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pi-rust-e5s9-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The agent-dir mcp.json: the fixture server at `exposure`.
fn write_mcp_json(agent_dir: &std::path::Path, exposure: &str) {
    let fixture = repo().join("tests/fixtures/mcp-server-fixture.mjs");
    std::fs::write(
        agent_dir.join("mcp.json"),
        json!({
            "mcpServers": {
                "fixture": {
                    "command": "node",
                    "args": [fixture.to_string_lossy()],
                    "exposure": exposure
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

/// One scenario run against the agent dir; asserts exit 0 and returns the
/// event log + stdout.
fn scenario_run(
    dir: &std::path::Path,
    agent_dir: &std::path::Path,
    script: Vec<Value>,
) -> (Vec<Value>, String) {
    let scenario = json!({
        "user_messages": ["use the mcp resources"],
        "model_scripts": [script],
    });
    let scen = dir.join("scenario.json");
    std::fs::write(&scen, scenario.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pi-rust"))
        .arg("--agent-dir")
        .arg(agent_dir)
        .arg("--scenario")
        .arg(&scen)
        .arg("--session-file")
        .arg(dir.join("session.jsonl"))
        .output()
        .expect("running pi-rust");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(0),
        "pi-rust exited non-zero\n{stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    (event_log(&stdout), stdout)
}

/// E5S9 acceptance 1: the resource tools execute natively against the fixture
/// server — the listings reach the model as JSON (the `server` tag + the
/// cleaned items, `_meta` dropped), the read returns the resource text; all
/// results land in the transcript.
#[test]
fn e5s9_resource_tools_called_results_in_transcript() {
    let dir = tmp_dir("resources");
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    write_mcp_json(&agent_dir, "direct");
    let (lines, stdout) = scenario_run(
        &dir,
        &agent_dir,
        vec![
            json!({ "tool_call": { "name": "list_mcp_resources", "input": { "server": "fixture" } } }),
            json!({ "tool_call": { "name": "list_mcp_resource_templates", "input": {} } }),
            json!({ "tool_call": { "name": "read_mcp_resource", "input": { "server": "fixture", "uri": "file://notes/readme.md" } } }),
            json!({ "tool_call": { "name": "mcp__fixture__echo", "input": { "text": "after-resources" } } }),
            json!({ "text": "resources done" }),
        ],
    );
    assert!(
        !lines
            .iter()
            .any(|l| l.get("kind").and_then(Value::as_str) == Some("extension_error")),
        "unexpected extension_error\n{stdout}"
    );

    let execs: Vec<&Value> = lines
        .iter()
        .filter(|l| l["kind"] == "tool_execution")
        .collect();
    let by_name = |n: &str| {
        execs
            .iter()
            .find(|t| t["name"] == Value::String(n.to_string()))
            .unwrap_or_else(|| panic!("{n} execution missing\n{stdout}"))
    };
    // The listing reaches the model as JSON tagged with its server; the
    // fixture's `_meta` is dropped (upstream `listed`); the template lists
    // through `uriTemplate`. (The event-log `result_summary` truncates at
    // 160 chars — the full content is asserted on the transcript below.)
    let list = by_name("list_mcp_resources");
    assert_eq!(list["blocked"], json!(false));
    let summary = list["result_summary"].as_str().unwrap();
    assert!(summary.contains("\"server\":\"fixture\""), "{summary}");
    assert!(summary.contains("file://"), "{summary}");
    let templates = by_name("list_mcp_resource_templates");
    assert_eq!(templates["blocked"], json!(false));
    // The read returns the resource text (the fixture's readme).
    let read = by_name("read_mcp_resource");
    let rsummary = read["result_summary"].as_str().unwrap();
    assert!(
        rsummary.contains("E5S9 resource fixture text"),
        "{rsummary}"
    );
    assert_eq!(read["blocked"], json!(false));
    // The regular MCP tool still round-trips next to them.
    assert_eq!(
        by_name("mcp__fixture__echo")["result_summary"],
        json!("echo:after-resources")
    );
    assert_eq!(execs.len(), 4, "expected 4 tool executions\n{stdout}");

    // The transcript carries the user + the assistant tool calls + the four
    // tool results + the final assistant text.
    let last = lines.last().expect("no stdout lines");
    assert_eq!(last["kind"], "transcript");
    let entries: Vec<&Value> = last["session"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("message"))
        .collect();
    let roles: Vec<&str> = entries
        .iter()
        .map(|e| e["message"]["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        vec![
            "user",
            "assistant",
            "toolResult",
            "toolResult",
            "toolResult",
            "toolResult",
            "assistant"
        ],
        "{roles:?}"
    );
    // The full tool-result text (the transcript, not the truncated event-log
    // summary): both resource URIs, the template, the read text; `_meta` is
    // dropped from the listing.
    let tool_texts: String = entries
        .iter()
        .filter(|e| e["message"]["role"] == "toolResult")
        .map(|e| {
            e["message"]["content"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|c| c.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        tool_texts.contains("file://notes/readme.md")
            && tool_texts.contains("file://notes/todo.txt"),
        "resource URIs in the transcript: {tool_texts}"
    );
    assert!(
        tool_texts.contains("file://notes/{path}"),
        "template in the transcript: {tool_texts}"
    );
    assert!(
        tool_texts.contains("E5S9 resource fixture text"),
        "read text in the transcript: {tool_texts}"
    );
    assert!(
        !tool_texts.contains("_meta"),
        "_meta must be dropped: {tool_texts}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// E5S9 acceptance 4: the agent dir's mcp.log carries the server's
/// `notifications/message` lifecycle lines (upstream format
/// `<time> [<server>] <level>[ <logger>:] <message>`): the initialize line,
/// the tools/call line, and the resource-read line.
#[test]
fn e5s9_mcp_log_lifecycle_lines() {
    let dir = tmp_dir("mcplog");
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    write_mcp_json(&agent_dir, "direct");
    scenario_run(
        &dir,
        &agent_dir,
        vec![
            json!({ "tool_call": { "name": "mcp__fixture__echo", "input": { "text": "log-check" } } }),
            json!({ "tool_call": { "name": "read_mcp_resource", "input": { "server": "fixture", "uri": "file://notes/todo.txt" } } }),
            json!({ "text": "logged" }),
        ],
    );

    let log_path = agent_dir.join("mcp.log");
    let log = std::fs::read_to_string(&log_path)
        .unwrap_or_else(|e| panic!("mcp.log missing at {}: {e}", log_path.display()));
    let lines: Vec<&str> = log.lines().collect();
    // The initialize lifecycle line (with the fixture logger).
    let init = lines
        .iter()
        .find(|l| l.ends_with(" [fixture] info fixture: initialized"))
        .unwrap_or_else(|| panic!("initialize log line missing\n{log}"));
    let ts = init.split(" [fixture]").next().unwrap();
    assert!(
        ts.contains('T') && ts.ends_with('Z') && ts.contains('.'),
        "ISO-8601 UTC timestamp (upstream toISOString): {ts}"
    );
    // The tools/call lifecycle line + the resource-read line.
    assert!(
        lines
            .iter()
            .any(|l| l.ends_with(" [fixture] info handled call echo")),
        "tools/call log line missing\n{log}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.ends_with(" [fixture] info read file://notes/todo.txt")),
        "resource-read log line missing\n{log}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// E5S9 acceptance 1 (declaration side, wire level): the RPC system message
/// declares the three resource tools when a `direct` server with resources
/// connects (the host's `syncResourceTools` exposure rule); a direct-only
/// server carries no `mcp_servers` prompt section (no indirect tools).
#[test]
fn e5s9_rpc_resource_tools_declared() {
    let dir = tmp_dir("rpc-declared");
    let agent_dir = dir.join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    write_mcp_json(&agent_dir, "direct");

    let mut child = Command::new(env!("CARGO_BIN_EXE_pi-rust"))
        .arg("--mode")
        .arg("rpc")
        .arg("--agent-dir")
        .arg(&agent_dir)
        .arg("--session-file")
        .arg(dir.join("s.jsonl"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawning pi-rust rpc");
    let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let pump_sink = sink.clone();
    let pump = {
        use std::io::BufRead;
        let out = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for l in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                pump_sink.lock().unwrap().push(l);
            }
        })
    };
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"id":"req_1","type":"prompt","message":"hello"}}"#
        )
        .unwrap();
    }
    // The first prompt waits for the direct servers (await_direct), so the
    // system message sees the connected fixture's declarations.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let system = loop {
        assert!(std::time::Instant::now() < deadline, "rpc prompt timed out");
        let found = {
            let lines = sink.lock().unwrap().clone();
            lines.iter().find_map(|l| {
                let v: Value = serde_json::from_str(l).ok()?;
                (v.get("type").and_then(Value::as_str) == Some("message_end")
                    && v["message"]["role"] == "system")
                    .then_some(v["message"].clone())
            })
        };
        if let Some(m) = found {
            break m;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let _ = child.kill();
    let _ = child.wait();
    let _ = pump.join();

    let names: Vec<&str> = system["toolsAdded"]
        .as_array()
        .unwrap_or_else(|| panic!("no toolsAdded: {system}"))
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    for tool in [
        "list_mcp_resources",
        "list_mcp_resource_templates",
        "read_mcp_resource",
    ] {
        assert!(names.contains(&tool), "{tool} not declared: {names:?}");
    }
    // The regular MCP tools are declared next to them...
    assert!(names.contains(&"mcp__fixture__echo"), "{names:?}");
    // ...but a direct-only server carries no `mcp_servers` section (the
    // section lists the codemode/deferred servers only).
    assert!(
        system["sections"].get("mcp_servers").is_none(),
        "direct-only server must not render the section: {}",
        system["sections"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
