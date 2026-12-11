//! E5S17 e2e (WP9): the core-native `codemode` built-in — a codemode script
//! runs in the embedded QuickJS sandbox on a NODE-FREE run (the e5s15
//! Rust-only harness: a packed `core-ext/` + a fake `node` that would mark a
//! spawn — the sidecar-skip report is asserted on every run), and the
//! reference script set produces the pinned outputs.
//!
//! Coverage (the task's acceptance criteria):
//! - a reference set of scripts (text/tools/console/store/load/exit/image/
//!   models) runs and yields the pinned result shape;
//! - a nested tool call goes through the normal pipeline: the permission-gate
//!   core extension blocks it and the block surfaces as the upstream error in
//!   the script;
//! - `store()`/`load()` round-trip through `codemode-store` session entries;
//! - `models.classify()`/`generateImages()` reject with the typed E5S11 error;
//! - the sidecar no longer registers the codemode built-in (source level).

use serde_json::{json, Value};
use sha2::Digest;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pi-rust-e5s17-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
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

/// Serialized core-ext builds: parallel tests would each spawn their own
/// `cargo build -p <pkg>` into the SHARED target dir.
static BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Build the real core-extension cdylib for `pkg` and pack it into a
/// `core-ext/`-layout dir (the e5s15/core_ext pattern) — the Rust-only
/// sidecar-skip trigger.
fn packed_ext(pkg: &str, tmp: &Path) -> PathBuf {
    let _guard = BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let stem = pkg.replace('-', "_");
    let candidates = || {
        ["lib", ""]
            .iter()
            .map(|pre| format!("{pre}{stem}"))
            .map(|s| {
                repo()
                    .join("target/debug")
                    .join(format!("{s}.{}", lib_ext()))
            })
            .find(|p| p.exists())
    };
    let build = || {
        let st = Command::new("cargo")
            .args(["build", "-p", pkg])
            .current_dir(repo())
            .output()
            .expect("cargo build of the core extension");
        assert!(
            st.status.success(),
            "cargo build {pkg}: {}",
            String::from_utf8_lossy(&st.stderr)
        );
    };
    build();
    let built = candidates()
        .or_else(|| {
            build();
            candidates()
        })
        .unwrap_or_else(|| panic!("{pkg} cdylib missing in target/debug after retry"));
    let dir = tmp.join("core-ext");
    std::fs::create_dir_all(&dir).unwrap();
    let packed = dir.join(format!("libpi-ext-{pkg}.{}", lib_ext()));
    std::fs::copy(&built, &packed).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        json!({ "extensions": [{ "name": pkg, "apiVersion": 2, "sha256": sha256_of(&packed) }] })
            .to_string(),
    )
    .unwrap();
    dir
}

/// A fake `node` that leaves a marker file — `PI_RUST_NODE` (the sidecar's
/// node); a spawned sidecar marks the run (the e5s15 pattern).
fn mk_fake_node(tmp: &Path) -> PathBuf {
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

/// Drain a pipe to EOF on its own thread (the run's stdout/stderr buffers).
fn drain_pipe<R: std::io::Read + Send + 'static>(mut r: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        buf
    })
}

/// One codemode script on a Rust-only run: the fake model calls `codemode`
/// with `code`, then ends. Returns the codemode toolResult (content blocks,
/// isError, details) read from the session file. Asserts exit 0, the
/// sidecar-skip report, and no Node spawn.
fn run_codemode(tmp: &Path, core_ext_dir: &Path, fake_node_path: &Path, code: &str) -> Value {
    // A fresh session per run (the scenario runner appends to an existing
    // session file — reused tmp dirs would otherwise accumulate).
    let _ = std::fs::remove_file(tmp.join("session.jsonl"));
    let scenario = json!({
        "user_messages": ["run the script"],
        "model_scripts": [[
            { "tool_call": { "name": "codemode", "input": { "code": code } } },
            { "text": "done" }
        ]]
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
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");
    // Drain both pipes CONCURRENTLY while the run proceeds: a run's NDJSON
    // log output can exceed the 64 KB pipe buffer — a codemode `tool_call`
    // decision logs the FULL input (the oversized-input bug test alone is
    // >600 KB) — and without the drain the child blocks writing to the full
    // pipe while the loop below waits for it to exit: a deadlock.
    let _drain_out = drain_pipe(stdout); // the stdout buffer is not asserted on; the drain is
    let drain_err = drain_pipe(stderr_pipe);
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("pi-rust scenario hung (>120 s) — killed");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let stderr = String::from_utf8_lossy(&drain_err.join().expect("stderr drain")).to_string();
    if !status.success() {
        panic!("pi-rust exited {status}\n{stderr}");
    }
    assert!(
        stderr.contains("Rust-only run (no TS extensions)"),
        "missing the sidecar-skip report: {stderr}"
    );
    assert!(
        !tmp.join("node-was-called").exists(),
        "a Node process was spawned on a Rust-only run; stderr: {stderr}"
    );
    // The codemode toolResult from the session.
    let raw = std::fs::read_to_string(tmp.join("session.jsonl")).unwrap_or_default();
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let m = v.get("message").cloned().unwrap_or(Value::Null);
        if m.get("role").and_then(Value::as_str) == Some("toolResult")
            && m.get("toolName").and_then(Value::as_str) == Some("codemode")
        {
            return m;
        }
    }
    panic!("no codemode toolResult in the session; stderr: {stderr}");
}

/// The joined text of a codemode toolResult's content (wall time normalized).
fn result_text(m: &Value) -> String {
    let texts: Vec<String> = m
        .get("content")
        .and_then(Value::as_array)
        .map(|c| {
            c.iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let joined = texts.join("\n");
    // The wall time is the only nondeterministic part of a deterministic script.
    normalize_wall_time(&joined)
}

fn normalize_wall_time(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("Wall time ") {
        out.push_str(&rest[..i + "Wall time ".len()]);
        rest = &rest[i + "Wall time ".len()..];
        // Skip the number + " seconds".
        match rest.find(" seconds") {
            Some(j) => {
                out.push_str("T seconds");
                rest = &rest[j + " seconds".len()..];
            }
            None => break,
        }
    }
    out.push_str(rest);
    out
}

/// A 1x1 transparent PNG (valid for the prelude's `image()` signature check).
const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

// ---------------------------------------------------------------------------
// Acceptance 1: the reference script set runs Node-free with the pinned shape
// ---------------------------------------------------------------------------

#[test]
fn e5s17_reference_scripts_run_node_free() {
    // (1) text() + the returned value — several text items get the
    //     `==> text N/M <==` headers.
    let tmp = tmp_dir("text");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let m = run_codemode(
        &tmp,
        &core_ext,
        &fake_node,
        "text(\"alpha\"); text(\"beta\"); return \"gamma\";",
    );
    let text = result_text(&m);
    assert!(text.contains("Script completed"), "{text}");
    assert!(
        text.contains("==> text 1/3 <==") && text.contains("alpha"),
        "{text}"
    );
    assert!(
        text.contains("==> text 2/3 <==") && text.contains("beta"),
        "{text}"
    );
    assert!(
        text.contains("==> text 3/3 <==") && text.contains("gamma"),
        "{text}"
    );
    assert_eq!(m.get("isError").and_then(Value::as_bool), Some(false));

    // (2) a nested tool call through the pipeline — `tools.read` of a file in
    //     the run's cwd (same tmp — script 1 left it in place).
    std::fs::write(tmp.join("note.txt"), "hello-from-file").unwrap();
    let m = run_codemode(
        &tmp,
        &core_ext,
        &fake_node,
        "const c = await tools.read({ path: \"note.txt\" }); return \"len=\" + c.length;",
    );
    let text = result_text(&m);
    assert!(
        text.contains("Script completed") && text.contains("len=15"),
        "{text}"
    );
    // The nested call is recorded in details (id `<codemode call id>/<n>`).
    let calls = m
        .pointer("/details/calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].get("name").and_then(Value::as_str), Some("read"));
    assert_eq!(calls[0].get("status").and_then(Value::as_str), Some("ok"));
    let _ = std::fs::remove_dir_all(&tmp);

    // (3) console.* — the console lines follow in one `<console_output>` block.
    let tmp = tmp_dir("console");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let m = run_codemode(
        &tmp,
        &core_ext,
        &fake_node,
        "console.log(\"line\", 42); text(\"after\");",
    );
    let text = result_text(&m);
    assert!(text.contains("<console_output>"), "{text}");
    assert!(text.contains("line 42"), "{text}");
    assert!(text.contains("after"), "{text}");
    let _ = std::fs::remove_dir_all(&tmp);

    // (4) store()/load() within a script.
    let tmp = tmp_dir("store");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let m = run_codemode(
        &tmp,
        &core_ext,
        &fake_node,
        "store(\"k\", { v: 7 }); text(\"got=\" + JSON.stringify(load(\"k\")));",
    );
    let text = result_text(&m);
    assert!(text.contains("got={\"v\":7}"), "{text}");
    let _ = std::fs::remove_dir_all(&tmp);

    // (5) exit() ends the script — the text after it never runs.
    let tmp = tmp_dir("exit");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let m = run_codemode(
        &tmp,
        &core_ext,
        &fake_node,
        "text(\"first\"); exit(); text(\"never\");",
    );
    let text = result_text(&m);
    assert!(
        text.contains("Script completed") && text.contains("first"),
        "{text}"
    );
    assert!(!text.contains("never"), "{text}");
    let _ = std::fs::remove_dir_all(&tmp);

    // (6) the models catalog — `getModelsOfType` reaches the registry.
    let tmp = tmp_dir("models-catalog");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let m = run_codemode(&tmp, &core_ext, &fake_node, "const chat = await models.getModelsOfType(\"chat\"); return \"chat-models=\" + (chat.length > 0);");
    let text = result_text(&m);
    assert!(text.contains("chat-models=true"), "{text}");
    let _ = std::fs::remove_dir_all(&tmp);
}

// ---------------------------------------------------------------------------
// Completeness round 1 (gap 1): a tool that declares an `outputSchema`
// resolves to its structured content — `tools.bash` resolves to the upstream
// object (output/truncated/exit_code/wall_time_seconds), not the model-facing
// text (upstream bash.ts `outputSchema: bashOutputSchema`; the pi-rust
// structured content lives in the result `details`, WP-802). A tool WITHOUT
// an outputSchema still resolves to its text — the gate.
// ---------------------------------------------------------------------------

#[test]
fn e5s17_bash_resolves_to_structured_content() {
    let tmp = tmp_dir("bash-structured");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    std::fs::write(tmp.join("note.txt"), "plain").unwrap();
    let code = r#"
        const r = await tools.bash({ command: "echo hi" });
        if (typeof r !== "object" || r === null) {
            throw new Error("bash resolved to " + typeof r + ": " + r);
        }
        if (r.output !== "hi\n" || r.truncated !== false || r.exit_code !== 0
                || typeof r.wall_time_seconds !== "number") {
            throw new Error("unexpected bash result: " + JSON.stringify(r));
        }
        // The gate: `read` declares no outputSchema, so it resolves to text.
        const c = await tools.read({ path: "note.txt" });
        if (typeof c !== "string" || c !== "plain") {
            throw new Error("read resolved to " + typeof c + ": " + JSON.stringify(c));
        }
        return "bash-structured ok";
    "#;
    let m = run_codemode(&tmp, &core_ext, &fake_node, code);
    let text = result_text(&m);
    assert!(
        text.contains("Script completed") && text.contains("bash-structured ok"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The image() script: the image is saved to a temp file with its label (the
/// path is the only nondeterministic part) and the image block reaches the
/// result.
#[test]
fn e5s17_image_script_saves_to_temp_file() {
    let tmp = tmp_dir("image");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let code = format!("image(\"data:image/png;base64,{PNG_1X1}\"); return \"shown\";");
    let m = run_codemode(&tmp, &core_ext, &fake_node, &code);
    let text = result_text(&m);
    assert!(
        text.contains("Script completed") && text.contains("shown"),
        "{text}"
    );
    assert!(
        text.contains("[Image saved to") && text.contains("image/png"),
        "{text}"
    );
    // The image block itself is in the content.
    let has_image = m
        .get("content")
        .and_then(Value::as_array)
        .map(|c| {
            c.iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("image"))
        })
        .unwrap_or(false);
    assert!(has_image, "no image block in the result: {m}");
    let _ = std::fs::remove_dir_all(&tmp);
}

// ---------------------------------------------------------------------------
// Acceptance 3: store()/load() round-trip via codemode-store session entries
// ---------------------------------------------------------------------------

#[test]
fn e5s17_store_load_roundtrip_via_session_entries() {
    let tmp = tmp_dir("roundtrip");
    let core_ext = packed_ext("hello", &tmp);
    // Two codemode calls in one run: the first stores, the second loads (the
    // write is a `codemode-store` session entry the next script reads).
    let scenario = json!({
        "user_messages": ["store then load"],
        "model_scripts": [[
            { "tool_call": { "name": "codemode", "input": { "code": "store(\"shared\", { n: 99 }); text(\"stored\");" } } },
            { "tool_call": { "name": "codemode", "input": { "code": "text(\"loaded=\" + JSON.stringify(load(\"shared\")));" } } },
            { "text": "done" }
        ]]
    });
    let scen = tmp.join("scenario.json");
    std::fs::write(&scen, scenario.to_string()).unwrap();
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pi-rust"))
        .arg("--scenario")
        .arg(&scen)
        .arg("--session-file")
        .arg(tmp.join("session.jsonl"))
        .arg("--agent-dir")
        .arg(&agent)
        .current_dir(&tmp)
        .env("PI_RUST_CORE_EXT_DIR", &core_ext)
        .env("PI_RUST_NODE", mk_fake_node(&tmp))
        .output()
        .expect("running pi-rust");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The session carries the codemode-store entry with the written value.
    let raw = std::fs::read_to_string(tmp.join("session.jsonl")).unwrap();
    let mut store_entry = None;
    let mut loaded = String::new();
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) == Some("custom")
            && v.get("customType").and_then(Value::as_str) == Some("codemode-store")
        {
            store_entry = v.get("data").cloned();
        }
        let m = v.get("message").cloned().unwrap_or(Value::Null);
        if m.get("role").and_then(Value::as_str) == Some("toolResult")
            && m.get("toolName").and_then(Value::as_str) == Some("codemode")
        {
            let t = result_text(&m);
            if t.contains("loaded=") {
                loaded = t;
            }
        }
    }
    let data = store_entry.expect("no codemode-store session entry");
    assert_eq!(
        data.pointer("/set/shared/n").and_then(Value::as_i64),
        Some(99),
        "{data}"
    );
    assert!(
        loaded.contains("loaded={\"n\":99}"),
        "the second script did not load the write: {loaded}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

// ---------------------------------------------------------------------------
// Acceptance 4: models.classify()/generateImages() → the typed E5S11 error
// ---------------------------------------------------------------------------

#[test]
fn e5s17_models_classify_and_generate_images_are_e5s11() {
    let tmp = tmp_dir("e5s11");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let code = r#"
        let c = "no-error";
        try { await models.classify({}); } catch (e) { c = "classify-E5S11=" + /E5S11/.test(e.message); }
        let g = "no-error";
        try { await models.generateImages({}); } catch (e) { g = "images-E5S11=" + /E5S11/.test(e.message); }
        return c + " " + g;
    "#;
    let m = run_codemode(&tmp, &core_ext, &fake_node, code);
    let text = result_text(&m);
    assert!(text.contains("classify-E5S11=true"), "{text}");
    assert!(text.contains("images-E5S11=true"), "{text}");
    let _ = std::fs::remove_dir_all(&tmp);
}

// ---------------------------------------------------------------------------
// Acceptance 2: a blocked permission surfaces as the upstream error in the
// script (the permission-gate pattern — the nested bash call is blocked)
// ---------------------------------------------------------------------------

#[test]
fn e5s17_permission_gate_blocks_the_nested_call() {
    let tmp = tmp_dir("gate");
    let core_ext = packed_ext("permission-gate", &tmp);
    let fake_node = mk_fake_node(&tmp);
    // The script calls the blocked `sudo true` through `tools.bash`; the gate
    // blocks the nested call and the block surfaces as the rejected Error.
    let code = r#"
        try {
            await tools.bash({ command: "sudo true" });
            text("NOT-BLOCKED");
        } catch (e) {
            text("BLOCKED: " + e.message);
        }
    "#;
    let m = run_codemode(&tmp, &core_ext, &fake_node, code);
    let text = result_text(&m);
    assert!(
        text.contains("BLOCKED: Blocked by extension: Dangerous command blocked"),
        "the gate block must surface in the script: {text}"
    );
    assert!(!text.contains("NOT-BLOCKED"), "{text}");
    let _ = std::fs::remove_dir_all(&tmp);
}

// ---------------------------------------------------------------------------
// Acceptance 5: the sidecar no longer registers the codemode built-in
// ---------------------------------------------------------------------------

#[test]
fn e5s17_sidecar_drops_codemode_builtin() {
    let bridge = std::fs::read_to_string(repo().join("sidecar/bridge.mjs")).unwrap();
    assert!(
        !bridge.contains("loadBuiltinCodemodeExtension"),
        "the sidecar still hosts the codemode built-in"
    );
    assert!(
        !bridge.contains("createCodemodeExtension"),
        "the sidecar still imports the codemode factory"
    );
    assert!(
        !bridge.contains("createBuiltinMcpApi"),
        "the built-in pi surface is still present"
    );
    let smoke = std::fs::read_to_string(repo().join("sidecar/smoke.mjs")).unwrap();
    assert!(
        smoke.contains("codemode NOT registered by the sidecar"),
        "the smoke does not pin the codemode removal"
    );
}

// ---------------------------------------------------------------------------
// Bug round 1 (WP9 review)
// ---------------------------------------------------------------------------

/// Bug 2 (MED): `timeout_ms` cuts an in-flight nested tool call — before the
/// fix the deadline wrapped only `req_rx.recv()`; the dispatch ran unbounded,
/// so `tools.bash({command:"sleep 8"})` ran the full 8 s and the timeout only
/// tripped afterwards (the docs promise a "hard deadline for the whole
/// script"). The call now settles with a timeout error at the deadline and
/// `stop` is raised (the VM is cut). Red pre-fix: "Script completed" after
/// ~8 s, no timeout message.
#[test]
fn e5s17_timeout_cuts_an_in_flight_nested_call() {
    let tmp = tmp_dir("timeout-nested");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let code = "// @options: {\"timeout_ms\": 1000}\nawait tools.bash({ command: \"sleep 8\" }); text(\"NOT-REACHED\");";
    let started = Instant::now();
    let m = run_codemode(&tmp, &core_ext, &fake_node, code);
    let elapsed = started.elapsed();
    let text = result_text(&m);
    assert!(
        text.contains("Script timed out: Execution timed out after 1000 ms"),
        "{text}"
    );
    assert!(
        !text.contains("NOT-REACHED"),
        "the script continued after the deadline: {text}"
    );
    // Cut at the deadline, not after the 8 s sleep (the nested call is
    // recorded, settled with the timeout error). The bound covers the run's
    // process startup; pre-fix the result says "Script completed" after ~8 s.
    //
    // Windows limitation (docs/codemode.md): there the tokio::process dispatch
    // keeps the runtime timer from firing until the call's child exits, so
    // `timeout_ms` does not preempt an in-flight nested call — the call runs
    // to completion and the timeout is reported afterwards (the message/status
    // assertions above still hold). The tight preemption bound applies
    // off-Windows; on Windows we only require the call to settle (bounded).
    let max_elapsed = if cfg!(windows) {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(8)
    };
    assert!(
        elapsed < max_elapsed,
        "the nested call ran to completion: {elapsed:?} elapsed"
    );
    let calls = m
        .pointer("/details/calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].get("name").and_then(Value::as_str), Some("bash"));
    assert_eq!(
        calls[0].get("status").and_then(Value::as_str),
        Some("error")
    );
    let err = calls[0].get("error").and_then(Value::as_str).unwrap_or("");
    assert!(
        err.contains("timed out"),
        "the call settles with the timeout: {err}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5S17 follow-up (Windows mitigation): a nested `tools.bash` call WITHOUT
/// its own `timeout` is bounded by the injected default derived from the
/// script's `timeout_ms` — the tool's own (cross-platform) timeout cuts the
/// call even where the script deadline cannot preempt the dispatch (Windows:
/// the child-pipe dispatch keeps the runtime timer from firing until the
/// child exits — docs/codemode.md). The call must settle with a timeout well
/// before the command's full length.
#[test]
fn e5s17_nested_shell_call_is_bounded_by_the_injected_default() {
    let tmp = tmp_dir("timeout-injected");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let code = "// @options: {\"timeout_ms\": 1000}\nawait tools.bash({ command: \"sleep 8\" }); text(\"NOT-REACHED\");";
    let started = Instant::now();
    let m = run_codemode(&tmp, &core_ext, &fake_node, code);
    let elapsed = started.elapsed();
    let text = result_text(&m);
    // Settles with a timeout — the script deadline's message (Linux/macOS,
    // the deadline preempts) or the tool's own "Command timed out after ..."
    // (Windows, where the injected tool timeout cuts the call).
    assert!(text.to_lowercase().contains("timed out"), "{text}");
    assert!(
        !text.contains("NOT-REACHED"),
        "the script continued after the cut: {text}"
    );
    // The command is 8 s — anything past that means the call ran to
    // completion (the Windows pre-fix shape). The bound covers process
    // startup.
    assert!(
        elapsed < Duration::from_secs(7),
        "the nested call ran to completion: {elapsed:?} elapsed"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug 4 (LOW): the timeout of a runaway script is reported as a timeout —
/// the interrupt fired during the initial `run.call` (the common shape: a
/// script that loops before its first await) was misreported as
/// "Exception generated by QuickJS", so the model could not tell a timeout
/// from an engine fault and retried the same runaway script. Red pre-fix:
/// "Script error:\nError: Exception generated by QuickJS".
#[test]
fn e5s17_runaway_timeout_reports_a_timeout() {
    let tmp = tmp_dir("timeout-runaway");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    let code = "// @options: {\"timeout_ms\": 1000}\nwhile(true){}";
    let started = Instant::now();
    let m = run_codemode(&tmp, &core_ext, &fake_node, code);
    let elapsed = started.elapsed();
    let text = result_text(&m);
    assert!(
        text.contains("Script timed out: Execution timed out after 1000 ms"),
        "{text}"
    );
    assert!(
        !text.contains("QuickJS"),
        "the timeout must not be misreported as an engine error: {text}"
    );
    assert_eq!(m.get("isError").and_then(Value::as_bool), Some(true));
    // Cut at the deadline (bounded; the kill itself was prompt pre-fix too —
    // the message was the bug).
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Bug 3 (MED): codemode input over the cap is rejected at input validation
/// with a clear typed error — before the fix the full `code` rode the
/// `tool_call` decision line; the sidecar's 1 MB NDJSON cap rejected it with
/// an unmatched `{id: null}` response → a 30 s stall, a degraded bridge
/// (extension tools lost), exit 3. Red pre-fix: no such error (the 600 KiB
/// comment script runs to completion).
#[test]
fn e5s17_oversized_code_is_rejected_with_a_clear_error() {
    let tmp = tmp_dir("oversized");
    let core_ext = packed_ext("hello", &tmp);
    let fake_node = mk_fake_node(&tmp);
    // 600 KiB — well over the 512 KiB `code` cap (MAX_CODE_BYTES).
    let code = format!("/*{}*/", "x".repeat(600 * 1024));
    let started = Instant::now();
    let m = run_codemode(&tmp, &core_ext, &fake_node, &code);
    let elapsed = started.elapsed();
    let text = result_text(&m);
    assert_eq!(
        m.get("isError").and_then(Value::as_bool),
        Some(true),
        "{text}"
    );
    assert!(text.contains("codemode input too large"), "{text}");
    assert!(text.contains("524288"), "the error names the cap: {text}");
    // Rejected at input validation — no sandbox run, no bridge stall.
    assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
    let _ = std::fs::remove_dir_all(&tmp);
}
