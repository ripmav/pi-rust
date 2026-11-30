//! WP-1210 (ADR 0006) in-core e2e: the real core loads in-process core
//! extensions — the manifest-verified `dlopen`, the in-process registry,
//! first-slot dispatch, and the Rust-only sidecar-skip (no Node process).
//! The scenario fake model drives the tool calls (no LLM, no sidecar);
//! the assertions run against the session file and the `[core]` startup
//! diagnostics on stderr.
//!
//! The `hello` library is the REAL `core-ext/hello` cdylib (built by
//! cargo, packed into a `core-ext/` layout with a valid manifest) — the
//! WP-1209 library, loaded here for the first time through the real core.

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
    let tmp = std::env::temp_dir().join(format!("pi-rust-wp1210-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    tmp
}

fn sha256_of(path: &Path) -> String {
    let mut h = Sha256::new();
    h.update(std::fs::read(path).unwrap());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// `chmod +x` (the fake-node script on unix; a no-op elsewhere).
fn make_executable(p: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// The four `packed_hello` e2e tests run in PARALLEL and each would spawn
/// its own `cargo build -p hello` child into the SHARED target dir: a
/// sibling cargo mid-rebuild can hold the cdylib away from `target/debug`
/// (a CI flake observed it — build exits 0, artifact momentarily absent),
/// so the ensure-build is serialized here (cargo's own file lock already
/// serializes the builds; this keeps the check-after-build inside the
/// window where no sibling cargo can be mid-rebuild).
static HELLO_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Build the real `hello` cdylib (dev profile — the same build the test
/// harness uses) and pack it into a `core-ext/`-layout dir. Returns the
/// dir; `manifest` is filled unless `sha_override`/`api` say otherwise
/// (the refusal tests corrupt one field).
fn packed_hello(tmp: &Path, sha_override: Option<&str>, api: u32) -> PathBuf {
    let _guard = HELLO_BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let candidates = || {
        // The cargo cdylib name: `libhello.<ext>` on unix, `hello.<ext>`
        // on Windows (no lib prefix).
        ["libhello", "hello"]
            .iter()
            .map(|stem| {
                repo()
                    .join("target/debug")
                    .join(format!("{stem}.{}", lib_ext()))
            })
            .find(|p| p.exists())
    };
    let build = || {
        let st = Command::new("cargo")
            .args(["build", "-p", "hello"])
            .current_dir(repo())
            .output()
            .expect("cargo build hello");
        assert!(
            st.status.success(),
            "cargo build hello: {}",
            String::from_utf8_lossy(&st.stderr)
        );
    };
    build();
    // The artifact can be momentarily absent right after a successful
    // build (a sibling cargo mid-rebuild rewrote it — the flake above);
    // one retry settles it.
    let built = candidates()
        .or_else(|| {
            build();
            candidates()
        })
        .unwrap_or_else(|| {
            panic!("hello cdylib missing in target/debug (libhello|hello) after retry")
        });
    let dir = tmp.join("core-ext");
    std::fs::create_dir_all(&dir).unwrap();
    let packed = dir.join(format!("libpi-ext-hello.{}", lib_ext()));
    std::fs::copy(&built, &packed).unwrap();
    let sha = sha_override.unwrap_or(&sha256_of(&packed)).to_string();
    std::fs::write(
        dir.join("manifest.json"),
        json!({ "extensions": [{ "name": "hello", "apiVersion": api, "sha256": sha }] })
            .to_string(),
    )
    .unwrap();
    dir
}

/// A raw-ABI stub cdylib (rustc, std only — no build system): `src`
/// exports `pi_ext_core_init_v1` and nothing else.
fn compile_stub(dir: &Path, stem: &str, src: &str) -> PathBuf {
    let out = dir.join(format!("libpi-ext-{stem}.{}", lib_ext()));
    let src_path = dir.join(format!("{stem}.rs"));
    std::fs::write(&src_path, src).unwrap();
    let st = Command::new("rustc")
        .args(["--edition", "2021", "--crate-type", "cdylib", "-O", "-o"])
        .arg(&out)
        .arg(&src_path)
        .output()
        .expect("running rustc");
    assert!(
        st.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    out
}

/// Run the binary headless with the scenario + a packed core-ext dir;
/// returns (status, stdout, stderr).
fn run_packed(
    tmp: &Path,
    scenario: &Value,
    core_ext_dir: &Path,
    extra_env: &[(&str, String)],
) -> (i32, String, String) {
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
        .current_dir(tmp) // a clean project dir: no TS extension anywhere
        .env("PI_RUST_CORE_EXT_DIR", core_ext_dir)
        .envs(extra_env.iter().cloned())
        .output()
        .expect("running pi-rust");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

/// The session's `toolResult` entries for `tool_name` (content texts +
/// the isError flags).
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

/// A `hello` scenario: the scripted model calls the `hello` tool once.
fn hello_scenario() -> Value {
    json!({
        "user_messages": ["greet bridge"],
        "model_scripts": [[
            { "tool_call": { "name": "hello", "input": { "name": "bridge" } } },
            { "text": "greeted" }
        ]]
    })
}

/// E1: the hello e2e in the real core — the in-process tool call returns
/// the WP-1209 contract (`Hello, bridge!` + no error) and the session
/// transcript carries the toolResult.
#[test]
fn hello_e2e_through_the_real_core() {
    let tmp = tmp_dir("hello");
    let dir = packed_hello(&tmp, None, 1);
    let (code, _stdout, stderr) = run_packed(&tmp, &hello_scenario(), &dir, &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    // Startup diagnostics: the loaded line (the report the cli logs).
    assert!(
        stderr.contains("core extension hello loaded: 1 tool(s)"),
        "missing load report: {stderr}"
    );
    // The in-process result: the hello contract.
    let results = tool_results(&tmp.join("session.jsonl"), "hello");
    assert_eq!(results.len(), 1, "one hello toolResult; stderr: {stderr}");
    assert_eq!(results[0].0, vec!["Hello, bridge!"], "{:?}", results[0].0);
    assert!(!results[0].1, "hello tool call must not be an error");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E2: the Rust-only run spawns NO Node process — a fake `node` that
/// leaves a marker file is never invoked (no TS extension is
/// discovered; the only extension work is the in-core hello).
#[test]
fn rust_only_run_spawns_no_node() {
    let tmp = tmp_dir("nonode");
    let dir = packed_hello(&tmp, None, 1);
    let marker = tmp.join("node-was-called");
    let fake_node = if cfg!(windows) {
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
        make_executable(&p);
        p
    };
    let (code, _stdout, stderr) = run_packed(
        &tmp,
        &hello_scenario(),
        &dir,
        &[("PI_RUST_NODE", fake_node.to_string_lossy().into())],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        !marker.exists(),
        "a Node process was spawned on a Rust-only run; stderr: {stderr}"
    );
    // The run reports the skip.
    assert!(
        stderr.contains("Rust-only run (no TS extensions)"),
        "missing skip report: {stderr}"
    );
    // …and the in-core tool still works.
    let results = tool_results(&tmp.join("session.jsonl"), "hello");
    assert_eq!(results[0].0, vec!["Hello, bridge!"]);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E3: a faulted library is skipped at load (init fails) — the session
/// continues and the OTHER library (hello) works.
#[test]
fn faulted_library_is_skipped_and_others_continue() {
    let tmp = tmp_dir("fault");
    let dir = packed_hello(&tmp, None, 1);
    // `broken` sorts before `hello`: the fault is first, hello loads after.
    compile_stub(
        &dir,
        "broken",
        "#[no_mangle]\npub extern \"C\" fn pi_ext_core_init_v1(_api: *const u8) -> i32 { 1 }\n",
    );
    // Re-sign the manifest with the extra entry.
    let hello_path = dir.join(format!("libpi-ext-hello.{}", lib_ext()));
    let broken_path = dir.join(format!("libpi-ext-broken.{}", lib_ext()));
    std::fs::write(
        dir.join("manifest.json"),
        json!({ "extensions": [
            { "name": "broken", "apiVersion": 1, "sha256": sha256_of(&broken_path) },
            { "name": "hello", "apiVersion": 1, "sha256": sha256_of(&hello_path) }
        ] })
        .to_string(),
    )
    .unwrap();
    let (code, _stdout, stderr) = run_packed(&tmp, &hello_scenario(), &dir, &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stderr.contains("core extension broken") && stderr.contains("init failed"),
        "missing fault skip report: {stderr}"
    );
    assert!(
        stderr.contains("core extension hello loaded: 1 tool(s)"),
        "hello must still load: {stderr}"
    );
    let results = tool_results(&tmp.join("session.jsonl"), "hello");
    assert_eq!(results[0].0, vec!["Hello, bridge!"]);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E4: a sha256 mismatch REFUSES the library (no silent load) — the tool
/// is simply absent; the scripted model call to it is a typed model-script
/// error and the run exits non-zero (the refusal is on stderr).
#[test]
fn sha256_mismatch_refuses_the_library() {
    let tmp = tmp_dir("sha");
    let dir = packed_hello(
        &tmp,
        Some("0000000000000000000000000000000000000000000000000000000000000000"),
        1,
    );
    let (code, _stdout, stderr) = run_packed(&tmp, &hello_scenario(), &dir, &[]);
    assert_ne!(code, 0, "a refused library must not serve its tool");
    assert!(
        stderr.contains("sha256 mismatch") && stderr.contains("refused"),
        "missing refusal report: {stderr}"
    );
    assert!(
        !stderr.contains("core extension hello loaded"),
        "the refused library must not load: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E5: a set-but-broken `PI_RUST_CORE_EXT_DIR` (WP-1210 bug fix 3):
/// ONE diagnostic (a typo'd/missing dir no longer yields a silent empty
/// registry) and the run continues — the normal discovery proceeds (this
/// clean cwd has no `core-ext/`, so the session simply runs without core
/// extensions).
#[test]
fn broken_core_ext_dir_override_logs_and_run_continues() {
    let tmp = tmp_dir("badenv");
    let bad = tmp.join("does-not-exist");
    let scenario = json!({
        "user_messages": ["hi"],
        "model_scripts": [[{ "text": "ok" }]]
    });
    let (code, _stdout, stderr) = run_packed(&tmp, &scenario, &bad, &[]);
    assert_eq!(
        code, 0,
        "a broken override must not break the run; stderr: {stderr}"
    );
    assert!(
        stderr.contains("PI_RUST_CORE_EXT_DIR=") && stderr.contains("is not a directory"),
        "missing broken-override diagnostic: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
