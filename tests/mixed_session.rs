//! WP-1211 (E1S3) mixed-session e2e: ALL THREE extension sources in ONE
//! session — a TS extension (the Node sidecar, `tests/fixtures/mixed-hello.ts`),
//! a Rust user extension (the `pi-ext-demo` v6 bridge subprocess, discovered
//! through its `pi-ext.toml` manifest) and the core extensions (the real
//! `core-ext/hello` cdylib + the `gate` cdylib fixture, in-process, the
//! FIRST decision slot).
//!
//! Proves, against the real binary:
//! - tools from all three sources are callable in one session (the
//!   in-process `hello`, the sidecar's `ts_greet`, the Rust peer's `ask` —
//!   each asserted on its own output; the `hello` result's `details` pin
//!   the CORE-EXT as the responder);
//! - the tool NAME collision rule across sources: all three register
//!   `hello`, the EARLIER source wins (the core extension), the later
//!   ones' tools are dropped (the once-per-collision diagnostics on
//!   stderr);
//! - the decision combination ORDER (core-ext first → sidecar → user
//!   peer) with first-block-wins: the core `gate` blocks a flagged call
//!   (the sidecar's transform never applied, the peer never asked), and
//!   when it passes, the sidecar's input transform threads through while
//!   the Rust peer's null contributes nothing (the WP-1207 combination
//!   rule).

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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

fn tmp_dir(tag: &str) -> PathBuf {
    let tmp = std::env::temp_dir().join(format!("pi-rust-wp1211-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    tmp
}

fn sha256_of(path: &Path) -> String {
    let mut h = Sha256::new();
    h.update(std::fs::read(path).unwrap());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Both e2e tests run in parallel and each would spawn its own cargo
/// children into the SHARED target dir: the ensure-build is serialized
/// here (same reason as `core_ext.rs`'s HELLO_BUILD_LOCK — a sibling cargo
/// mid-rebuild can hold a fresh artifact away; one retry settles it).
static BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run `cargo <args>` (if the artifact is missing) and return the first
/// existing candidate (with one rebuild retry).
fn ensure_artifact(args: &[&str], candidates: impl Fn() -> Option<PathBuf>) -> PathBuf {
    let _guard = BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let build = || {
        let st = Command::new("cargo")
            .args(args)
            .current_dir(repo())
            .output()
            .expect("cargo build");
        assert!(
            st.status.success(),
            "cargo build {args:?}: {}",
            String::from_utf8_lossy(&st.stderr)
        );
    };
    if candidates().is_none() {
        build();
    }
    candidates()
        .or_else(|| {
            build();
            candidates()
        })
        .unwrap_or_else(|| panic!("artifact missing after build: {args:?}"))
}

/// The real `core-ext/hello` cdylib (the WP-1209 library).
fn hello_cdylib() -> PathBuf {
    let ext = lib_ext();
    ensure_artifact(&["build", "-p", "hello"], || {
        // The cargo cdylib name: `libhello.<ext>` on unix, `hello.<ext>`
        // on Windows (no lib prefix).
        ["libhello", "hello"]
            .iter()
            .map(|stem| repo().join("target/debug").join(format!("{stem}.{ext}")))
            .find(|p| p.exists())
    })
}

/// The `gate` cdylib fixture (the core extension with the `tool_call`
/// handler).
fn gate_cdylib() -> PathBuf {
    let ext = lib_ext();
    ensure_artifact(&["build", "-p", "core-ext-gate"], || {
        // The cargo cdylib name is built from the LIB name (underscores):
        // `libcore_ext_gate.<ext>` on unix, `core_ext_gate.<ext>` on
        // Windows (no lib prefix); the hyphenated variants are kept as a
        // safety net.
        [
            "libcore_ext_gate",
            "core_ext_gate",
            "libcore-ext-gate",
            "core-ext-gate",
        ]
        .iter()
        .map(|stem| repo().join("target/debug").join(format!("{stem}.{ext}")))
        .find(|p| p.exists())
    })
}

/// The `pi-ext-demo` binary — the real Rust user-extension peer (the
/// WP-1208 e2e uses the same binary).
fn demo_bin() -> PathBuf {
    let bin = if cfg!(windows) {
        let mut b = repo().join("target/debug/pi-ext-demo");
        b.set_extension("exe");
        b
    } else {
        repo().join("target/debug/pi-ext-demo")
    };
    ensure_artifact(&["build", "-p", "pi-ext", "--bin", "pi-ext-demo"], || {
        bin.exists().then_some(bin.clone())
    })
}

/// Pack the real `hello` cdylib and the `gate` fixture cdylib into a
/// `core-ext/`-layout dir with a valid manifest (both entries, valid
/// shas). The loader sorts by name (`gate` before `hello`) — both load.
fn packed_core_exts(tmp: &Path) -> PathBuf {
    let dir = tmp.join("core-ext");
    std::fs::create_dir_all(&dir).unwrap();
    let hello_packed = dir.join(format!("libpi-ext-hello.{}", lib_ext()));
    let gate_packed = dir.join(format!("libpi-ext-gate.{}", lib_ext()));
    std::fs::copy(hello_cdylib(), &hello_packed).unwrap();
    std::fs::copy(gate_cdylib(), &gate_packed).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        json!({ "extensions": [
            { "name": "gate", "apiVersion": 2, "sha256": sha256_of(&gate_packed) },
            { "name": "hello", "apiVersion": 2, "sha256": sha256_of(&hello_packed) },
        ] })
        .to_string(),
    )
    .unwrap();
    dir
}

/// The Rust user extension: the `pi-ext-demo` binary behind a
/// `pi-ext.toml` manifest (the WP-1208 discovery marker) — a CLI-scope
/// `--extension-dir` target (always loaded; no trust gate).
fn demo_ext_dir(tmp: &Path) -> PathBuf {
    let dir = tmp.join("exts").join("demo-peer");
    std::fs::create_dir_all(&dir).unwrap();
    // Escape backslashes for the TOML basic string (Windows paths).
    let bin_escaped = demo_bin().to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        dir.join("pi-ext.toml"),
        format!("name = \"demo-peer\"\ndescription = \"WP-1211 mixed e2e: the Rust user extension (pi-ext-demo)\"\nbin = \"{bin_escaped}\"\n"),
    )
    .unwrap();
    dir
}

/// One headless mixed-session run: the TS fixture via the sidecar + the
/// demo peer (discovered Rust extension) via `--extension-dir`, the packed
/// core extensions via `PI_RUST_CORE_EXT_DIR`. Returns (exit code, stdout
/// event log, stderr).
fn run_mixed(
    workdir: &Path,
    scenario: &Value,
    core_ext_dir: &Path,
    ts_ext: &Path,
    demo_dir: &Path,
) -> (i32, String, String) {
    let scen = workdir.join("scenario.json");
    std::fs::write(&scen, scenario.to_string()).unwrap();
    let agent = workdir.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pi-rust"))
        .current_dir(workdir) // a clean project dir: nothing else discovered
        .arg("--extension-dir")
        .arg(ts_ext.to_string_lossy().into_owned())
        .arg("--extension-dir")
        .arg(demo_dir.to_string_lossy().into_owned())
        .arg("--agent-dir")
        .arg(&agent)
        .arg("--scenario")
        .arg(&scen)
        .arg("--session-file")
        .arg(workdir.join("session.jsonl"))
        .env("PI_RUST_CORE_EXT_DIR", core_ext_dir)
        .output()
        .expect("running pi-rust");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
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

/// One `tool_execution` event from the log (by tool name).
fn tool_execution<'a>(lines: &'a [Value], name: &str) -> &'a Value {
    lines
        .iter()
        .find(|l| {
            l.get("kind").and_then(Value::as_str) == Some("tool_execution")
                && l.get("name").and_then(Value::as_str) == Some(name)
        })
        .unwrap_or_else(|| panic!("no tool_execution for {name}: {lines:?}"))
}

/// The `tool_call` decision event for the bash call with `command`.
fn tool_call_decision<'a>(lines: &'a [Value], command: &str) -> &'a Value {
    lines
        .iter()
        .find(|l| {
            l.get("kind").and_then(Value::as_str) == Some("decision")
                && l.get("name").and_then(Value::as_str) == Some("tool_call")
                && l.pointer("/request/input/command").and_then(Value::as_str) == Some(command)
        })
        .unwrap_or_else(|| panic!("no tool_call decision for {command}: {lines:?}"))
}

/// The session's `toolResult` message for `tool_name` (the final
/// transcript entry, upstream v3 shape).
fn session_tool_result(session: &Path, tool_name: &str) -> Value {
    let raw = std::fs::read_to_string(session).unwrap_or_default();
    raw.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| {
            let m = v.get("message").cloned().unwrap_or(Value::Null);
            m.get("role").and_then(Value::as_str) == Some("toolResult")
                && m.get("toolName").and_then(Value::as_str) == Some(tool_name)
        })
        .and_then(|v| v.get("message").cloned())
        .unwrap_or_else(|| panic!("no toolResult for {tool_name} in {session:?}"))
}

/// M1: tools from all three sources in one session + the `hello` name
/// collision (the earlier source — the core extension — wins; the later
/// sources' tools are dropped).
#[test]
fn mixed_session_three_source_tools_and_name_collision() {
    let tmp = tmp_dir("tools");
    let work = tmp.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let core_ext_dir = packed_core_exts(&tmp);
    let demo_dir = demo_ext_dir(&tmp);
    let ts_ext = repo().join("tests/fixtures/mixed-hello.ts");

    let scenario = json!({
        "user_messages": ["mix all three extension sources"],
        "model_scripts": [[
            { "tool_call": { "name": "hello", "input": { "name": "bridge" } } },
            { "tool_call": { "name": "ts_greet", "input": { "name": "bridge" } } },
            { "tool_call": { "name": "ask", "input": {} } },
            { "text": "mixed run complete" }
        ]]
    });

    let (code, stdout, stderr) = run_mixed(&work, &scenario, &core_ext_dir, &ts_ext, &demo_dir);
    assert_eq!(code, 0, "mixed run failed\n{stderr}");
    let lines = event_log(&stdout);

    // All three sources loaded: the two core extensions (in-process) and
    // the Rust peer (spawned subprocess).
    assert!(
        stderr.contains("core extension hello loaded: 1 tool(s)"),
        "the hello core extension must load: {stderr}"
    );
    assert!(
        stderr.contains("core extension gate loaded: 0 tool(s)"),
        "the gate core extension must load: {stderr}"
    );
    assert!(
        stderr.contains("spawning Rust extension demo-peer"),
        "the Rust user extension must be spawned: {stderr}"
    );

    // The three-source tool calls, each from its own source:
    // 1. `hello` — the core extension (the collision winner below).
    let hello = tool_execution(&lines, "hello");
    assert_eq!(hello["blocked"], json!(false), "{hello}");
    assert_eq!(
        hello["result_summary"], "Hello, bridge!",
        "the core extension's hello must answer: {hello}"
    );
    // The `details` pin the CORE-EXT as the responder: the demo's `hello`
    // returns plain text without `details`, and the sidecar's `hello`
    // (dropped by the collision) would say `TS hello: bridge`.
    let session_hello = session_tool_result(&work.join("session.jsonl"), "hello");
    assert_eq!(
        session_hello["details"]["greeted"],
        json!("bridge"),
        "the hello result must carry the core extension's details: {session_hello}"
    );
    // 2. `ts_greet` — the sidecar's own tool.
    let ts_greet = tool_execution(&lines, "ts_greet");
    assert_eq!(
        ts_greet["result_summary"], "TS says: bridge",
        "the sidecar's tool must answer: {ts_greet}"
    );
    // 3. `ask` — the Rust peer's dialog tool: headless (no UI
    // capability advertised) the peer resolves the confirm with the
    // upstream no-UI default (declined) — no `extension_ui_request`
    // crosses the bridge (the noOp UI context, the sidecar's exact
    // headless behavior).
    let ask = tool_execution(&lines, "ask");
    assert_eq!(
        ask["result_summary"], "declined",
        "the Rust peer's dialog tool must resolve with the headless default: {ask}"
    );
    assert!(
        !lines
            .iter()
            .any(|l| l.get("kind").and_then(Value::as_str) == Some("extension_ui_request")),
        "headless: no dialog may open\n{stdout}"
    );

    // The name collision: all three sources register `hello` — the
    // EARLIER source (the core extension) owns it; the sidecar's and the
    // peer's are dropped (one diagnostic each, naming the loser).
    assert!(
        stderr.contains("tool collision: 'hello' from sidecar dropped"),
        "the sidecar's hello must be dropped: {stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|l| l.contains("tool collision: 'hello' from") && l.contains("demo-peer")),
        "the peer's hello must be dropped: {stderr}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

/// M2: the decision combination order — core-ext first → sidecar → user
/// peer, with first-block-wins.
///
/// A: the core `gate` blocks (`input.gate == "block"`) → the final result
/// is blocked with the core extension's reason, the sidecar's transform is
/// never applied and the peer is never asked (short-circuit).
/// B: the core passes → the sidecar's in-place transform threads through,
/// the Rust peer's null contributes nothing (its response carries no
/// marker), and the final input is exactly the threaded one.
#[test]
fn mixed_session_decision_order_and_first_block_wins() {
    let tmp = tmp_dir("decision");
    let work = tmp.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let core_ext_dir = packed_core_exts(&tmp);
    let demo_dir = demo_ext_dir(&tmp);
    let ts_ext = repo().join("tests/fixtures/mixed-hello.ts");

    let scenario = json!({
        "user_messages": ["gate both ways"],
        "model_scripts": [[
            { "tool_call": { "name": "bash", "input": { "command": "echo gated-block", "gate": "block" } } },
            { "tool_call": { "name": "bash", "input": { "command": "echo gated-pass", "gate": "pass" } } },
            { "text": "mixed decisions done" }
        ]]
    });

    let (code, stdout, stderr) = run_mixed(&work, &scenario, &core_ext_dir, &ts_ext, &demo_dir);
    assert_eq!(code, 0, "mixed run failed\n{stderr}");
    let lines = event_log(&stdout);

    // A: the core extension blocks first — the later sources are not asked.
    let dec_block = tool_call_decision(&lines, "echo gated-block");
    assert_eq!(
        dec_block["response"]["result"]["block"],
        json!(true),
        "the core gate must block: {dec_block}"
    );
    assert_eq!(
        dec_block["response"]["result"]["reason"], "core gate blocks (in-process core extension)",
        "the block must carry the CORE extension's reason: {dec_block}"
    );
    assert!(
        dec_block["response"]["input"]
            .get("sidecar_touched")
            .is_none(),
        "after a core block the sidecar's transform must never be applied: {dec_block}"
    );
    let te_block = lines
        .iter()
        .find(|l| {
            l.get("kind").and_then(Value::as_str) == Some("tool_execution")
                && l.pointer("/input/command").and_then(Value::as_str) == Some("echo gated-block")
        })
        .expect("the blocked bash tool_execution: {stdout}");
    assert_eq!(te_block["blocked"], json!(true), "{te_block}");
    assert_eq!(
        te_block["result_summary"],
        "Blocked by extension: core gate blocks (in-process core extension)",
        "{te_block}"
    );
    assert!(
        te_block["input"].get("sidecar_touched").is_none(),
        "the blocked call must keep the pre-sidecar input: {te_block}"
    );

    // B: the core passes — the sidecar's transform threads through and the
    // Rust peer's null contributes nothing (its echo is the identity, so
    // the final input is exactly the sidecar's: no extra peer marker).
    let dec_pass = tool_call_decision(&lines, "echo gated-pass");
    assert_eq!(
        dec_pass["response"].get("result"),
        Some(&Value::Null),
        "no source blocks the pass-through: {dec_pass}"
    );
    assert_eq!(
        dec_pass["response"]["input"]["sidecar_touched"],
        json!(true),
        "the sidecar's transform must be applied: {dec_pass}"
    );
    assert_eq!(
        dec_pass["response"]["input"].as_object().unwrap().len(),
        3,
        "the final input is exactly the threaded one (command, gate, sidecar_touched): {dec_pass}"
    );
    let te_pass = lines
        .iter()
        .find(|l| {
            l.get("kind").and_then(Value::as_str) == Some("tool_execution")
                && l.pointer("/input/command").and_then(Value::as_str) == Some("echo gated-pass")
        })
        .expect("the pass-through bash tool_execution: {stdout}");
    assert_eq!(te_pass["blocked"], json!(false), "{te_pass}");
    assert_eq!(
        te_pass["input"]["sidecar_touched"],
        json!(true),
        "the executed input carries the sidecar's transform: {te_pass}"
    );
    assert_eq!(
        te_pass["result_summary"], "gated-pass",
        "the transformed input must execute: {te_pass}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
