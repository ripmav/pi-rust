//! E5S15 e2e (WP7): the core-native `tool_search` — the scripted-model
//! search runs on a Node-free layout (no sidecar: the Rust-only skip rule
//! — a packed `core-ext/` + no TS extensions; a fake `node` that would
//! mark a spawn is never invoked). The declaration/activation assertions
//! use the e5s9 rpc pattern (sidecar present — the declaration is
//! core-side; see the `rpc_system_message` note for why not rust-only).
//!
//! The scripted model searches the core's MCP tools (the stdio fixture at
//! `deferred` exposure) by name/description/params; the results match the
//! upstream BM25 ranking on the fixture set (pinned with the deterministic
//! vectors in `src/tool_search.rs`'s unit tests — same ranker, same
//! tokens). The sidecar source-level negative + the `smoke.mjs` negative
//! pin the removal of the sidecar's built-in hosting.
//!
//! Patterns: tests/e5s9_mcp.rs (scenario runs, the fixture config, the rpc
//! system-message read) + tests/core_ext.rs (the packed-hello Rust-only
//! harness, the fake node).

use serde_json::{json, Value};
use sha2::Digest;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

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
    let dir = std::env::temp_dir().join(format!("pi-rust-e5s15-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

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

/// The tests of this file run in PARALLEL and each would spawn its own
/// `cargo build -p hello` into the SHARED target dir (a sibling cargo
/// mid-rebuild can hold the cdylib away from `target/debug`) — the
/// ensure-build is serialized here (the tests/core_ext.rs pattern).
static HELLO_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Build the real `hello` cdylib (dev profile) and pack it into a
/// `core-ext/`-layout dir — the Rust-only skip trigger (a packed
/// `libpi-ext-*.so|dylib|dll` + no TS extensions).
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

/// A fake `node` that leaves a marker file — set as `PI_RUST_NODE` (the
/// sidecar's node), so a spawned sidecar marks the run; the MCP fixture's
/// own `node` (PATH) is unaffected.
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

/// The agent-dir mcp.json: the fixture server at `exposure`.
fn write_mcp_json(agent_dir: &Path, exposure: &str) {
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

/// One scenario run on a Rust-only layout (packed core-ext + fake node +
/// clean cwd); asserts exit 0, the skip report and the no-spawn marker;
/// returns the event log + stderr. Bounded (the e5s9 pattern): a hung run
/// is killed after 120 s so the test fails instead of hanging CI.
fn rust_only_scenario_run(
    tmp: &Path,
    core_ext_dir: &Path,
    fake_node_path: &Path,
    script: Vec<Value>,
) -> (Vec<Value>, String) {
    let scenario = json!({
        "user_messages": ["find the tools"],
        "model_scripts": [script],
    });
    let scen = tmp.join("scenario.json");
    std::fs::write(&scen, scenario.to_string()).unwrap();
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pi-rust"))
        .arg("--scenario")
        .arg(&scen)
        .arg("--session-file")
        .arg(tmp.join("session.jsonl"))
        .arg("--agent-dir")
        .arg(&agent)
        .current_dir(tmp) // the clean project dir (no TS extension anywhere)
        .env("PI_RUST_CORE_EXT_DIR", core_ext_dir)
        .env("PI_RUST_NODE", fake_node_path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawning pi-rust");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            if !status.success() {
                let out = child.wait_with_output().expect("wait");
                panic!(
                    "pi-rust exited {}\n{}",
                    status,
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("pi-rust scenario hung (>120 s) — killed");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = child.wait_with_output().expect("wait");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("Rust-only run (no TS extensions)"),
        "missing the sidecar-skip report: {stderr}"
    );
    assert!(
        !tmp.join("node-was-called").exists(),
        "a Node process was spawned on a Rust-only run; stderr: {stderr}"
    );
    (event_log(&String::from_utf8_lossy(&out.stdout)), stderr)
}

/// The session's `toolResult` entries for `tool_name` (content texts +
/// the isError flags), read from the session file.
fn tool_results(session: &Path, tool_name: &str) -> Vec<(Vec<String>, bool)> {
    let raw = std::fs::read_to_string(session).unwrap_or_default();
    let mut out = Vec::new();
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let m = v.get("message").cloned().unwrap_or(Value::Null);
        if m.get("role").and_then(Value::as_str) != Some("toolResult")
            || m.get("toolName").and_then(Value::as_str) != Some(tool_name)
        {
            continue;
        }
        let texts: Vec<String> = m
            .get("content")
            .and_then(Value::as_array)
            .map(|c| {
                c.iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        out.push((
            texts,
            m.get("isError").and_then(Value::as_bool).unwrap_or(false),
        ));
    }
    out
}

/// E5S15 acceptance 1 + 4: on a Node-free run (no sidecar) the scripted
/// model searches the core's MCP tools — `text input` ranks the fixture
/// `echo` (description + the `text` property name), `mcp fixture` matches
/// BOTH tools' name terms but returns ONLY the not-yet-loaded one (the
/// first search loaded `echo` — the loaded set excludes it, the upstream
/// `!active.includes` rule), and the loaded tool round-trips. The result
/// text is the upstream shape, byte-exact on the first search.
#[test]
fn e5s15_scenario_search_ranks_and_loads() {
    let tmp = tmp_dir("search");
    let core_ext = packed_hello(&tmp);
    let fake_node = fake_node(&tmp);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    write_mcp_json(&agent, "deferred");
    let (lines, _stderr) = rust_only_scenario_run(
        &tmp,
        &core_ext,
        &fake_node,
        vec![
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "text input" } } }),
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "mcp fixture" } } }),
            json!({ "tool_call": { "name": "mcp__fixture__echo", "input": { "text": "loaded-by-search" } } }),
            json!({ "text": "search done" }),
        ],
    );
    let execs: Vec<&Value> = lines
        .iter()
        .filter(|l| l["kind"] == "tool_execution")
        .collect();
    assert_eq!(execs.len(), 3, "expected 3 tool executions\n{lines:?}");
    // Search 1: the description + params match — `echo` only (the
    // deterministic fixture vector; the score pin lives in src/tool_search.rs).
    let summary1 = execs[0]["result_summary"].as_str().unwrap();
    assert!(
        summary1.contains("Loaded 1 tool") && summary1.contains("mcp__fixture__echo"),
        "{summary1}"
    );
    // Search 2: `mcp fixture` matches both tools' NAME terms — but `echo`
    // is loaded (search 1), so only `counter` comes back. (Without the
    // loaded set this would be "Loaded 2 tools".)
    let summary2 = execs[1]["result_summary"].as_str().unwrap();
    assert!(
        summary2.contains("Loaded 1 tool")
            && summary2.contains("mcp__fixture__counter")
            && !summary2.contains("mcp__fixture__echo"),
        "{summary2}"
    );
    // The loaded tool round-trips next to the searches.
    assert_eq!(execs[2]["result_summary"], json!("echo:loaded-by-search"));
    // The transcript carries the upstream result text byte-exact on the
    // first search (the full text, not the truncated event summary).
    let results = tool_results(&tmp.join("session.jsonl"), "tool_search");
    assert_eq!(results.len(), 2, "two tool_search results");
    assert_eq!(
        results[0].0,
        vec![
            "Loaded 1 tool. They are available from your next call:\n- mcp__fixture__echo: Returns the input text prefixed with echo:"
        ],
        "{:?}",
        results[0]
    );
    assert!(!results[0].1, "search 1 must not be an error");
    assert!(
        results[1].0[0]
            .contains("- mcp__fixture__counter: Increments and returns the process-local counter"),
        "{:?}",
        results[1]
    );
    assert!(!results[1].1, "search 2 must not be an error");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S15 edge behavior (the upstream `execute` contract on a Node-free
/// run): a query without matches answers `No matching tools found.`; an
/// empty query and a non-positive limit are typed tool errors (the session
/// continues — never a model-script abort).
#[test]
fn e5s15_scenario_search_no_match_and_typed_errors() {
    let tmp = tmp_dir("edges");
    let core_ext = packed_hello(&tmp);
    let fake_node = fake_node(&tmp);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    write_mcp_json(&agent, "deferred");
    rust_only_scenario_run(
        &tmp,
        &core_ext,
        &fake_node,
        vec![
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "zzz nothing matches" } } }),
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "" } } }),
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "echo", "limit": 0 } } }),
            json!({ "text": "edge done" }),
        ],
    );
    let results = tool_results(&tmp.join("session.jsonl"), "tool_search");
    assert_eq!(results.len(), 3, "three tool_search results");
    // No match: a successful empty result.
    assert_eq!(results[0].0, vec!["No matching tools found."]);
    assert!(!results[0].1);
    // Typed errors (upstream's `throw`s, as error tool results).
    assert_eq!(results[1].0, vec!["query must not be empty"]);
    assert!(results[1].1, "empty query must be an error result");
    assert_eq!(results[2].0, vec!["limit must be a positive integer"]);
    assert!(results[2].1, "limit 0 must be an error result");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S15 bug round 1 (MED): `limit` is declared `"type": "number"` and
/// upstream checks `Number.isInteger(max)` on a JS double — an integral
/// float (`8.0`, what a float-serializing gateway emits for `8`) must
/// behave like `8`, and a huge integral float (`1e19`, upstream-valid)
/// must be accepted via the saturating cast. Genuinely non-integral /
/// non-positive / non-number limits keep the typed error.
#[test]
fn e5s15_scenario_search_float_limit() {
    let tmp = tmp_dir("float-limit");
    let core_ext = packed_hello(&tmp);
    let fake_node = fake_node(&tmp);
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    write_mcp_json(&agent, "deferred");
    rust_only_scenario_run(
        &tmp,
        &core_ext,
        &fake_node,
        vec![
            // `8.0` behaves like `8`: the same single-tool load as T-01.
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "text input", "limit": 8.0 } } }),
            // Non-integral / non-positive / non-number: the typed error.
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "echo", "limit": 8.5 } } }),
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "echo", "limit": -1 } } }),
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "echo", "limit": "8" } } }),
            // `1e19` passes the limit gate (saturating cast, upstream
            // `Number.isInteger(1e19)`) — the query matches nothing, so a
            // successful empty result, NOT a limit error.
            json!({ "tool_call": { "name": "tool_search", "input": { "query": "zzz nothing matches", "limit": 1e19 } } }),
            json!({ "text": "float limit done" }),
        ],
    );
    let results = tool_results(&tmp.join("session.jsonl"), "tool_search");
    assert_eq!(results.len(), 5, "five tool_search results");
    // The float limit succeeds and loads exactly like the integer limit
    // (the byte-exact upstream result text of T-01's first search).
    assert_eq!(
        results[0].0,
        vec![
            "Loaded 1 tool. They are available from your next call:\n- mcp__fixture__echo: Returns the input text prefixed with echo:"
        ],
        "{:?}",
        results[0]
    );
    assert!(!results[0].1, "limit 8.0 must not be an error");
    // The invalid limits keep the typed error (the session continues).
    for r in results.iter().skip(1).take(3) {
        assert_eq!(r.0, vec!["limit must be a positive integer"], "{r:?}");
        assert!(r.1, "an invalid limit must be an error result");
    }
    // `1e19` passed the limit gate (a successful empty result).
    assert_eq!(results[4].0, vec!["No matching tools found."]);
    assert!(!results[4].1);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Wait until the fixture server's `initialized` line lands in mcp.log
/// (the E5S9 lifecycle log) — the deterministic pre-prompt gate for the
/// declaration tests (the deferred server connects in the background; the
/// first rpc prompt does NOT wait for it).
fn wait_fixture_connected(agent_dir: &Path) {
    let log_path = agent_dir.join("mcp.log");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(log) = std::fs::read_to_string(&log_path) {
            if log
                .lines()
                .any(|l| l.ends_with(" [fixture] info fixture: initialized"))
            {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "fixture never connected (mcp.log: {:?})",
            std::fs::read_to_string(&log_path).ok()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// One rpc-mode run (the e5s9 rpc-test pattern — the sidecar present, as
/// in CI): prompt `hi`, read the system message, kill the child. The
/// declaration under test is core-side (`merged_tool_defs`); the sidecar
/// no longer registers `tool_search` (E5S15 — source test + smoke pin it),
/// so whatever `toolsAdded` carries is the core's.
///
/// NOTE: a Rust-only (`--mode rpc` + packed core-ext) run is NOT used
/// here: it hangs non-deterministically on the BASE branch (pre-existing,
/// outside WP7 — the task log records the repro; the headless scenario
/// path is unaffected). The Node-free exposure is proven by the scenario
/// tests above.
fn rpc_system_message(tmp: &Path, agent_dir: &Path, session: &str, gate: Option<&Path>) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_pi-rust"))
        .arg("--mode")
        .arg("rpc")
        .arg("--agent-dir")
        .arg(agent_dir)
        .arg("--session-file")
        .arg(tmp.join(session))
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
    // The gate runs AFTER the spawn (the host connects at session start)
    // and BEFORE the prompt: the deferred/direct fixture is connected when
    // the first prompt builds the system message (the first rpc prompt does
    // NOT wait for indirect servers).
    if let Some(dir) = gate {
        wait_fixture_connected(dir);
    }
    {
        use std::io::Write;
        writeln!(
            child.stdin.take().unwrap(),
            r#"{{"id":"req_1","type":"prompt","message":"hi"}}"#
        )
        .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let system = loop {
        assert!(Instant::now() < deadline, "rpc prompt timed out");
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
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = child.kill();
    let _ = child.wait();
    let _ = pump.join();
    system
}

/// E5S15 acceptance 1 (declaration side) + 2: with the fixture at
/// `deferred` exposure, the system message declares `tool_search` with
/// the upstream name/parameters/description (the activation: searchable
/// MCP tools are present). The `mcp_servers` section names it as the
/// reach mechanism. (The fixture's deferred tools stay undeclared — the
/// search is what declares them.)
#[test]
fn e5s15_rpc_tool_search_declared_when_searchable() {
    let tmp = tmp_dir("rpc-declared");
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    write_mcp_json(&agent, "deferred");
    let system = rpc_system_message(&tmp, &agent, "s1.jsonl", Some(&agent));
    let tools = system["toolsAdded"]
        .as_array()
        .unwrap_or_else(|| panic!("no toolsAdded: {system}"));
    let tool_search = tools
        .iter()
        .find(|t| t["name"] == "tool_search")
        .unwrap_or_else(|| panic!("tool_search not declared: {tools:?}"));
    // The upstream tool name + parameters (models rely on the name).
    assert_eq!(
        tool_search["parameters"],
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query for deferred tools." },
                "limit": { "type": "number", "description": "Maximum number of tools to return. Defaults to 8." }
            },
            "required": ["query"]
        }),
        "{tool_search}"
    );
    assert_eq!(
        tool_search["description"],
        json!(upstream_tool_search_description()),
        "the description must be the upstream TOOL_SEARCH_DESCRIPTION"
    );
    // The fixture's deferred tools stay OUT of the declaration (searchable,
    // not declared) — only the search tool joins.
    assert!(
        !tools.iter().any(|t| t["name"] == "mcp__fixture__echo"),
        "deferred tools must not be declared before a search: {tools:?}"
    );
    // The prompt section names the reach mechanism (E5S9).
    assert!(
        system["sections"]
            .get("mcp_servers")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("- mcp__fixture (tool_search)")),
        "{}",
        system["sections"]
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The upstream description text, spelled out here so the wire assertion
/// above is independent of the constant under test.
fn upstream_tool_search_description() -> String {
    "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`."
        .to_string()
}

/// E5S15 acceptance 2: with no MCP tools configured, `tool_search` is not
/// active (the upstream activation semantics); a `direct`-only server also
/// keeps it inactive (its tools are declared to the model already — there
/// is nothing to search).
#[test]
fn e5s15_rpc_tool_search_absent_without_searchable_tools() {
    let tmp = tmp_dir("rpc-absent");

    // (a) No mcp.json at all.
    let agent_a = tmp.join("agent-none");
    std::fs::create_dir_all(&agent_a).unwrap();
    let system = rpc_system_message(&tmp, &agent_a, "sa.jsonl", None);
    let names: Vec<&str> = system["toolsAdded"]
        .as_array()
        .unwrap_or_else(|| panic!("no toolsAdded: {system}"))
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert!(
        !names.contains(&"tool_search"),
        "tool_search must not be active without MCP tools: {names:?}"
    );

    // (b) A direct-only server: its tools are declared directly — the
    // search tool stays inactive (upstream: no deferred server → the tool
    // stays inactive).
    let agent_b = tmp.join("agent-direct");
    std::fs::create_dir_all(&agent_b).unwrap();
    write_mcp_json(&agent_b, "direct");
    let system = rpc_system_message(&tmp, &agent_b, "sb.jsonl", Some(&agent_b));
    let names: Vec<&str> = system["toolsAdded"]
        .as_array()
        .unwrap_or_else(|| panic!("no toolsAdded: {system}"))
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert!(
        names.contains(&"mcp__fixture__echo"),
        "the direct fixture must be declared: {names:?}"
    );
    assert!(
        !names.contains(&"tool_search"),
        "tool_search must not be active with direct-only tools: {names:?}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S15 acceptance 3 (source level): the sidecar no longer registers the
/// built-in tool-search (the core hosts it natively) — the hosting function
/// and its call are gone from bridge.mjs, and the smoke pins the negative.
#[test]
fn e5s15_sidecar_source_drops_tool_search() {
    let bridge = std::fs::read_to_string(repo().join("sidecar/bridge.mjs")).unwrap();
    assert!(
        !bridge.contains("createToolSearchExtension"),
        "the sidecar still imports the tool-search factory"
    );
    assert!(
        !bridge.contains("loadBuiltinToolSearchExtension"),
        "the sidecar still hosts the tool-search built-in"
    );
    assert!(
        !bridge.contains("createBuiltinExtension(\"tool-search\")"),
        "the sidecar still creates the tool-search built-in"
    );
    // E5S17 removed the last built-in (codemode) hosting too — the core hosts
    // it natively (src/codemode/); that removal is pinned by
    // tests/e5s17_codemode.rs. (E5S16 removed the llama built-in hosting —
    // pinned by tests/e5s16_llama.rs.)
    assert!(!bridge.contains("loadBuiltinCodemodeExtension"));
    let smoke = std::fs::read_to_string(repo().join("sidecar/smoke.mjs")).unwrap();
    assert!(
        smoke.contains("tool_search NOT registered by the sidecar"),
        "the smoke must pin the negative"
    );
}
