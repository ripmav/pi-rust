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
/// window where no sibling cargo can be mid-rebuild). The `packed_gate`
/// tests share the same hazard with a sibling hello build and use their
/// own lock (the locks are per test-FILE: cargo's global file lock does
/// the cross-lock serialization).
static HELLO_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static GATE_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static RULES_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static CUSTOMIZER_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static DEPS_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static PLAN_MODE_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Build the real `hello` cdylib (dev profile — the same build the test
/// harness uses) and pack it into a `core-ext/`-layout dir. Returns the
/// dir; `manifest` is filled unless `sha_override`/`api` say otherwise
/// (the refusal tests corrupt one field).
fn packed_hello(tmp: &Path, sha_override: Option<&str>, api: u32) -> PathBuf {
    packed_ext("hello", &HELLO_BUILD_LOCK, tmp, sha_override, api)
}

/// WP-1212: the real `permission-gate` cdylib, packed the same way
/// (its own build lock — see the lock comment above).
fn packed_gate(tmp: &Path, sha_override: Option<&str>, api: u32) -> PathBuf {
    packed_ext("permission-gate", &GATE_BUILD_LOCK, tmp, sha_override, api)
}

/// WP-1213: the real `claude-rules` cdylib, packed the same way (its
/// own build lock — see the lock comment above).
fn packed_rules(tmp: &Path, sha_override: Option<&str>, api: u32) -> PathBuf {
    packed_ext("claude-rules", &RULES_BUILD_LOCK, tmp, sha_override, api)
}

/// WP-1214: the real `prompt-customizer` cdylib, packed the same way
/// (its own build lock — see the lock comment above).
fn packed_customizer(tmp: &Path, sha_override: Option<&str>, api: u32) -> PathBuf {
    packed_ext(
        "prompt-customizer",
        &CUSTOMIZER_BUILD_LOCK,
        tmp,
        sha_override,
        api,
    )
}

/// WP-1215: the real `with-deps` cdylib, packed the same way (its own
/// build lock — see the lock comment above). The first core-ext crate
/// with its OWN external dependency (`humantime` — the crate's own
/// Cargo.toml, not the workspace root); the `cargo build -p with-deps`
/// below resolves it for this member only (the root manifest is
/// untouched).
fn packed_deps(tmp: &Path, sha_override: Option<&str>, api: u32) -> PathBuf {
    packed_ext("with-deps", &DEPS_BUILD_LOCK, tmp, sha_override, api)
}

/// WP-1216: the real `plan-mode` cdylib, packed the same way (its own
/// build lock — see the lock comment above). The deep-API reference
/// port (the only one exercising the full surface: flag, commands,
/// shortcut, tool decisions, context filtering, before_agent_start,
/// turn/agent tracking, get/setActiveTools, appendEntry +
/// resume-restore, sendMessage/sendUserMessage, the dialog UI).
fn packed_plan_mode(tmp: &Path, sha_override: Option<&str>, api: u32) -> PathBuf {
    packed_ext("plan-mode", &PLAN_MODE_BUILD_LOCK, tmp, sha_override, api)
}

/// Build the real core-extension cdylib for `pkg` (dev profile — the
/// same build the test harness uses) and pack it into a `core-ext/`-
/// layout dir. Returns the dir; the manifest is filled unless
/// `sha_override`/`api` say otherwise (the refusal tests corrupt one
/// field).
fn packed_ext(
    pkg: &str,
    build_lock: &std::sync::Mutex<()>,
    tmp: &Path,
    sha_override: Option<&str>,
    api: u32,
) -> PathBuf {
    let _guard = build_lock.lock().unwrap_or_else(|e| e.into_inner());
    // Cargo names the cdylib after the crate with dashes as underscores
    // (`libpermission_gate.<ext>` for the `permission-gate` crate).
    let stem = pkg.replace('-', "_");
    let candidates = || {
        // The cargo cdylib name: `lib<stem>.<ext>` on unix, `<stem>.<ext>`
        // on Windows (no lib prefix).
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
    // The artifact can be momentarily absent right after a successful
    // build (a sibling cargo mid-rebuild rewrote it — the flake above);
    // one retry settles it.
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
    let sha = sha_override.unwrap_or(&sha256_of(&packed)).to_string();
    std::fs::write(
        dir.join("manifest.json"),
        json!({ "extensions": [{ "name": pkg, "apiVersion": api, "sha256": sha }] }).to_string(),
    )
    .unwrap();
    dir
}

/// A raw-ABI stub cdylib (rustc, std only — no build system): `src`
/// exports `pi_ext_core_init_v2` and nothing else.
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
/// `cwd` is the project dir the scan-driven extensions see as
/// `ctx.cwd` (usually `tmp` itself — a clean project dir with no TS
/// extension anywhere). Returns (status, stdout, stderr).
fn run_packed(
    tmp: &Path,
    cwd: &Path,
    scenario: &Value,
    core_ext_dir: &Path,
    extra_env: &[(&str, String)],
    extra_args: &[&str],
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
        .args(extra_args)
        .current_dir(cwd) // the project dir (no TS extension anywhere)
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
    let dir = packed_hello(&tmp, None, 2);
    let (code, _stdout, stderr) = run_packed(&tmp, &tmp, &hello_scenario(), &dir, &[], &[]);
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

/// The release-smoke layout (the v1.4.0 failure, 2026-12-02): the binary
/// is packed NEXT TO a `core-ext/` dir (manifest + libraries) and run from
/// a cwd whose tree carries a `core-ext/` SOURCE dir (no manifest, no
/// packed libraries — the repo checkout). Discovery must find the PACKED
/// dir (the executable's dir is walked before the cwd's), not the source
/// shadow — otherwise the bundled extensions load silently not at all.
/// No `PI_RUST_CORE_EXT_DIR` override: the discovery itself is the pin.
#[test]
fn packed_dir_wins_over_the_cwd_source_shadow() {
    let tmp = tmp_dir("release-layout");
    // The release layout: <dist>/pi-rust + <dist>/core-ext/ (packed).
    let dist = tmp.join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    let packed = packed_hello(&tmp, None, 2); // tmp/core-ext (build + pack)
    std::fs::create_dir_all(dist.join("core-ext")).unwrap();
    for entry in std::fs::read_dir(&packed).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), dist.join("core-ext").join(entry.file_name())).unwrap();
    }
    std::fs::copy(env!("CARGO_BIN_EXE_pi-rust"), dist.join("pi-rust")).unwrap();
    make_executable(&dist.join("pi-rust"));
    // The cwd tree with the dev-tree shadow (a source core-ext dir).
    let proj = tmp.join("proj");
    std::fs::create_dir_all(proj.join("core-ext")).unwrap();
    let agent = tmp.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // The release smoke's invocation, no override env.
    let out = Command::new(dist.join("pi-rust"))
        .arg("--provider")
        .arg("fake")
        .arg("--prompt")
        .arg("hi")
        .arg("--agent-dir")
        .arg(&agent)
        .current_dir(&proj)
        .env_remove("PI_RUST_CORE_EXT_DIR")
        .output()
        .expect("running the packed pi-rust");
    let code = out.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stderr.contains("core extension hello loaded: 1 tool(s)"),
        "the packed dir next to the exe must win over the cwd source shadow: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// E2: the Rust-only run spawns NO Node process — a fake `node` that
/// leaves a marker file is never invoked (no TS extension is
/// discovered; the only extension work is the in-core hello).
#[test]
fn rust_only_run_spawns_no_node() {
    let tmp = tmp_dir("nonode");
    let dir = packed_hello(&tmp, None, 2);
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
        &tmp,
        &hello_scenario(),
        &dir,
        &[("PI_RUST_NODE", fake_node.to_string_lossy().into())],
        &[],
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
    let dir = packed_hello(&tmp, None, 2);
    // `broken` sorts before `hello`: the fault is first, hello loads after.
    compile_stub(
        &dir,
        "broken",
        "#[no_mangle]\npub extern \"C\" fn pi_ext_core_init_v2(_api: *const u8) -> i32 { 1 }\n",
    );
    // Re-sign the manifest with the extra entry.
    let hello_path = dir.join(format!("libpi-ext-hello.{}", lib_ext()));
    let broken_path = dir.join(format!("libpi-ext-broken.{}", lib_ext()));
    std::fs::write(
        dir.join("manifest.json"),
        json!({ "extensions": [
            { "name": "broken", "apiVersion": 2, "sha256": sha256_of(&broken_path) },
            { "name": "hello", "apiVersion": 2, "sha256": sha256_of(&hello_path) }
        ] })
        .to_string(),
    )
    .unwrap();
    let (code, _stdout, stderr) = run_packed(&tmp, &tmp, &hello_scenario(), &dir, &[], &[]);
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
        2,
    );
    let (code, _stdout, stderr) = run_packed(&tmp, &tmp, &hello_scenario(), &dir, &[], &[]);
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
    let (code, _stdout, stderr) = run_packed(&tmp, &tmp, &scenario, &bad, &[], &[]);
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

/// G1 (WP-1212, ADR 0005): the `permission-gate` e2e in the REAL core —
/// the same headless scenario as the unmodified TS original
/// (`bridge_scenario_end_to_end`: the `sudo true` step, through the
/// sidecar — the A/B baseline this stays green against): the dangerous
/// bash commands are BLOCKED with the original's exact no-UI reason and
/// NEVER EXECUTED. The not-executed probe: a `rm -rf <victim>` that, if
/// the bash tool had run it, would have deleted the victim dir (with its
/// marker file) — the dir must survive the run. The TUI/dialog half of
/// the original's scenario (confirm via `ui.select` → the command runs)
/// is the dlopen host's scripted-dialog cycle
/// (`core-ext/permission-gate/tests/host.rs`): the seam the real core
/// drives (`CoreExtHost::ui_request` blocks on the TUI answer), so the
/// dialog is proven at the seam rather than through a PTY.
#[test]
fn permission_gate_headless_blocks_dangerous_bash_and_does_not_execute() {
    let tmp = tmp_dir("gate");
    let dir = packed_gate(&tmp, None, 2);
    // The not-executed probe (contained in the test tmp dir: even a
    // failed gate would only `rm -rf` this path).
    let victim = tmp.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("marker"), "do not delete").unwrap();
    let scenario = json!({
        "user_messages": ["run the gate checks"],
        "model_scripts": [[
            { "tool_call": { "name": "bash", "input": { "command": "sudo true" } } },
            // Forward slashes: the bash tool runs Git Bash on Windows,
            // which translates `/c/...`-style paths (backslashes would
            // be a literal file name there — the blocked probe would
            // then not see the real dir on a gate failure).
            { "tool_call": { "name": "bash", "input": { "command": format!("rm -rf {}", victim.display().to_string().replace('\\', "/")) } } },
            { "text": "done" }
        ]]
    });
    let (code, _stdout, stderr) = run_packed(&tmp, &tmp, &scenario, &dir, &[], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    // Startup report: the real cdylib loaded through the manifest gate.
    assert!(
        stderr.contains("core extension permission-gate loaded: 0 tool(s)"),
        "missing load report: {stderr}"
    );
    // NOT executed: the blocked `rm -rf` never ran.
    assert!(
        victim.join("marker").exists(),
        "the blocked bash command must not execute"
    );
    // The session transcript: BOTH dangerous calls recorded as blocked
    // toolResults with the original's exact no-UI reason (the core
    // records `Blocked by extension: <reason>`, `isError: true`).
    let results = tool_results(&tmp.join("session.jsonl"), "bash");
    assert_eq!(
        results.len(),
        2,
        "both bash calls must be recorded; stderr: {stderr}"
    );
    for (texts, is_err) in &results {
        assert_eq!(
            texts,
            &vec![
                "Blocked by extension: Dangerous command blocked (no UI for confirmation)"
                    .to_string()
            ],
            "the original's exact block reason"
        );
        assert!(*is_err, "a blocked call is an error toolResult");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// G2 (WP-1212): a SAFE bash command passes the gate in the real core
/// (the other half of the original's scoping — only the dangerous
/// patterns block): it executes, the session carries the real output,
/// and no block reason appears anywhere. The execution proof is the
/// recorded command output (cross-platform: a path in the command
/// string breaks on Windows, where the bash tool runs Git Bash — the
/// same reason the scenario commands above carry no paths).
#[test]
fn permission_gate_safe_bash_proceeds_in_the_real_core() {
    let tmp = tmp_dir("gate-safe");
    let dir = packed_gate(&tmp, None, 2);
    let scenario = json!({
        "user_messages": ["run the safe check"],
        "model_scripts": [[
            { "tool_call": { "name": "bash", "input": { "command": "echo gate-safe-ok" } } },
            { "text": "done" }
        ]]
    });
    let (code, _stdout, stderr) = run_packed(&tmp, &tmp, &scenario, &dir, &[], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stderr.contains("core extension permission-gate loaded: 0 tool(s)"),
        "missing load report: {stderr}"
    );
    // Executed (the safe command ran for real — its output is recorded)
    // and not blocked.
    let results = tool_results(&tmp.join("session.jsonl"), "bash");
    assert_eq!(results.len(), 1, "one bash toolResult; stderr: {stderr}");
    assert!(
        results[0].0.iter().any(|t| t.contains("gate-safe-ok")),
        "the safe bash command must execute for real: {:?}",
        results[0].0
    );
    assert!(
        !results[0]
            .0
            .iter()
            .any(|t| t.contains("Blocked by extension")),
        "the safe command must not be blocked: {:?}",
        results[0].0
    );
    assert!(!results[0].1, "the safe command must not be an error");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The stdout event-log lines (one JSON object per line — the
/// headless NDJSON contract).
fn stdout_lines(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("stdout line not JSON: {l}: {e}"))
        })
        .collect()
}

/// R-01 (WP-1213, ADR 0005): the `claude-rules` e2e in the REAL core
/// — the same scenario as the unmodified TS original (T5,
/// `tests/extension_bridge.rs`' `claude_rules_system_prompt_injection`
/// — the A/B baseline this stays green against): the original's
/// fixture (one `.claude/rules/testing.md`) is scanned on
/// `session_start` (the notify lands on the event log through the
/// core-ext UI seam) and the `before_agent_start` decision carries
/// the byte-exact `## Project Rules` append in the rendered
/// `systemPrompt`.
#[test]
fn claude_rules_injects_project_rules_in_the_real_core() {
    let tmp = tmp_dir("rules");
    let dir = packed_rules(&tmp, None, 2);
    // The original T5 fixture, byte for byte.
    let proj = tmp.join("proj");
    std::fs::create_dir_all(proj.join(".claude/rules")).unwrap();
    std::fs::write(
        proj.join(".claude/rules/testing.md"),
        "# Testing\nAlways run tests.\n",
    )
    .unwrap();
    let scenario = json!({ "user_messages": ["hi"], "model_scripts": [[{ "text": "done" }]] });
    let (code, stdout, stderr) = run_packed(&tmp, &proj, &scenario, &dir, &[], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    // Startup report: the real cdylib loaded through the manifest gate.
    assert!(
        stderr.contains("core extension claude-rules loaded: 0 tool(s)"),
        "missing load report: {stderr}"
    );
    let lines = stdout_lines(&stdout);
    // The scan's notify (the core-ext UI seam: headless → the event
    // log's NDJSON stdout) — the sidecar's headless no-UI request
    // shape (`ui_default`, `agent.rs`), the original's exact text.
    let notify = lines
        .iter()
        .find(|l| {
            l.get("kind").and_then(Value::as_str) == Some("extension_ui_request")
                && l.get("method").and_then(Value::as_str) == Some("notify")
        })
        .expect("notify line missing\n{stdout}");
    assert_eq!(
        notify["message"], "Found 1 rule(s) in .claude/rules/",
        "the original's exact notify"
    );
    assert_eq!(
        notify["response"],
        Value::Null,
        "F&F: no reply line (the sidecar parity)"
    );
    // The injection: the rendered systemPrompt (the decision's
    // response — the same observation point the original T5 uses) is
    // the base prompt + the original's section, byte for byte.
    let bas = lines
        .iter()
        .find(|l| {
            l.get("kind").and_then(Value::as_str) == Some("decision")
                && l.get("name").and_then(Value::as_str) == Some("before_agent_start")
        })
        .expect("before_agent_start decision missing\n{stdout}");
    let sp = bas["response"]["systemPrompt"]
        .as_str()
        .expect("rendered systemPrompt missing\n{bas}");
    assert!(
        sp.contains("## Project Rules"),
        "rules section missing\n{sp}"
    );
    assert!(
        sp.ends_with(
            "\n\n## Project Rules\n\nThe following project rules are available in .claude/rules/:\n\n- .claude/rules/testing.md\n\nWhen working on tasks related to these rules, use the read tool to load the relevant rule files for guidance.\n"
        ),
        "byte-exact section missing\n{sp}"
    );
    // No extension errors anywhere (the original T5's guard).
    assert!(
        !lines
            .iter()
            .any(|l| l.get("kind").and_then(Value::as_str) == Some("extension_error")),
        "unexpected extension_error\n{stdout}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// R-02 (WP-1213): NO rules dir → no notify, NO injection (the WP
/// acceptance: "no injection when the directory is absent") — the
/// `before_agent_start` decision answers the empty object and the
/// prompt is unchanged.
#[test]
fn claude_rules_absent_dir_no_injection() {
    let tmp = tmp_dir("rules-absent");
    let dir = packed_rules(&tmp, None, 2);
    // A project dir WITHOUT any `.claude` tree.
    let proj = tmp.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let scenario = json!({ "user_messages": ["hi"], "model_scripts": [[{ "text": "done" }]] });
    let (code, stdout, stderr) = run_packed(&tmp, &proj, &scenario, &dir, &[], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stderr.contains("core extension claude-rules loaded: 0 tool(s)"),
        "missing load report: {stderr}"
    );
    let lines = stdout_lines(&stdout);
    // No notify (the original fires one only when rules are found) —
    // headless, the no-UI request shape (the sidecar parity).
    assert!(
        !lines.iter().any(|l| {
            l.get("kind").and_then(Value::as_str) == Some("extension_ui_request")
                && l.get("method").and_then(Value::as_str) == Some("notify")
        }),
        "no notify when the rules dir is absent\n{stdout}"
    );
    // The decision still happens (the extension is subscribed) but
    // contributes nothing: no `systemPrompt` in the response.
    let bas = lines
        .iter()
        .find(|l| {
            l.get("kind").and_then(Value::as_str) == Some("decision")
                && l.get("name").and_then(Value::as_str) == Some("before_agent_start")
        })
        .expect("before_agent_start decision missing\n{stdout}");
    assert!(
        bas["response"].get("systemPrompt").is_none(),
        "no injection for an absent dir: {bas}"
    );
    assert!(
        !lines
            .iter()
            .any(|l| l.get("kind").and_then(Value::as_str) == Some("extension_error")),
        "unexpected extension_error\n{stdout}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// C-01 (WP-1214, ADR 0005): the `prompt-customizer` e2e in the REAL
/// core — the same scenario as the unmodified TS original (the A/B
/// baseline `tests/extension_bridge.rs`'
/// `before_agent_start_system_prompt_options` stays green through the
/// sidecar): on every `before_agent_start` the core sends the FRESH
/// `systemPromptOptions` (the active built-in tools + the discovered
/// skills), the port answers the original's EXACT `tool_guidance`
/// lines (byte for byte), and the core renders the set section into
/// the run's system prompt (the `<tool_guidance>` wrap — pinned at the
/// unit level, `agent.rs`' `wp1214_sections_tests`). The two user
/// turns pin the per-turn re-compute: the core rebuilds the options
/// fresh each run (the snapshot reflects the CURRENT active tools —
/// `set_active_tools` is a reserved no-op in v1) and the handler
/// re-reads them (no session cache).
///
/// The built-in tools (read/bash/edit/write) are always active in the
/// real core, so the section is always SET here — the DELETED path
/// (nothing applies) is unreachable by construction and is pinned at
/// the seam instead (`core-ext/prompt-customizer/tests/host.rs` + the
/// port's unit tests: `tool_guidance: null`).
#[test]
fn prompt_customizer_renders_tool_guidance_in_the_real_core() {
    let tmp = tmp_dir("customizer");
    let dir = packed_customizer(&tmp, None, 2);
    // A project dir with ONE skill (discovered at `<cwd>/.pi/skills`,
    // trust-gated — `--approve` resolves it headless).
    let proj = tmp.join("proj");
    let skill = proj.join(".pi/skills/greet");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: greet\ndescription: say hi back\n---\nGreet the user.\n",
    )
    .unwrap();
    // Two turns (the per-turn re-compute).
    let scenario = json!({
        "user_messages": ["hi", "again"],
        "model_scripts": [[{ "text": "one" }], [{ "text": "two" }]]
    });
    let (code, stdout, stderr) = run_packed(&tmp, &proj, &scenario, &dir, &[], &["--approve"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    // Startup report: the real cdylib loaded through the manifest gate.
    assert!(
        stderr.contains("core extension prompt-customizer loaded: 0 tool(s)"),
        "missing load report: {stderr}"
    );
    let lines = stdout_lines(&stdout);
    // One decision per run (the extension is subscribed).
    let decisions: Vec<&Value> = lines
        .iter()
        .filter(|l| {
            l.get("kind").and_then(Value::as_str) == Some("decision")
                && l.get("name").and_then(Value::as_str) == Some("before_agent_start")
        })
        .collect();
    assert_eq!(decisions.len(), 2, "one decision per run\n{stdout}");
    for bas in &decisions {
        // The FRESH options (the core's BuildSystemPromptOptions
        // subset): all four built-in tools + the discovered skill.
        let selected = bas["request"]["systemPromptOptions"]["selectedTools"]
            .as_array()
            .expect("request systemPromptOptions.selectedTools missing\n{bas}");
        for t in ["read", "bash", "edit", "write"] {
            assert!(
                selected.iter().any(|x| x == t),
                "selectedTools must include {t}\n{bas}"
            );
        }
        let skills = bas["request"]["systemPromptOptions"]["skills"]
            .as_array()
            .expect("request systemPromptOptions.skills missing\n{bas}");
        assert_eq!(
            skills.len(),
            1,
            "the project skill must be discovered\n{bas}"
        );
        assert_eq!(skills[0]["name"], "greet");
        // The port's answer: the original's EXACT guidance, byte for
        // byte (the tool→line map, the order, the skills line) — the
        // section is SET (a string value).
        let guidance = bas["response"]["sections"]["tool_guidance"]
            .as_str()
            .expect("response sections.tool_guidance missing\n{bas}");
        assert_eq!(
            guidance,
            "- Use `read` for file contents; it supports text and images.\n\
             - For large files, use `offset` and `limit` to read in chunks.\n\
             - Use `bash` for file operations such as `ls`, `find`, and `grep`.\n\
             - Use `edit` for precise text replacements that match existing content exactly.\n\
             - Use `write` to create new files or replace existing files completely.\n\
             - Available skills: greet."
        );
    }
    // No extension errors anywhere (the original's guard).
    assert!(
        !lines
            .iter()
            .any(|l| l.get("kind").and_then(Value::as_str) == Some("extension_error")),
        "unexpected extension_error\n{stdout}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// D-01 (WP-1215, ADR 0005): the `with-deps` e2e in the REAL core —
/// the same scenario as the unmodified TS original (the A/B baseline
/// `tests/extension_bridge.rs`' `bridge_scenario_end_to_end` loads the
/// original `with-deps/` dir — npm `ms` resolved — through the
/// sidecar): the first `core-ext` crate with its OWN external
/// dependency (`humantime`, declared in the crate's own Cargo.toml, not
/// the workspace root) loads through the manifest gate and its
/// `parse_duration` tool returns the original's byte-exact output for
/// `1h` and the original's exact `Invalid duration` error for an
/// invalid input.
#[test]
fn with_deps_parse_duration_in_the_real_core() {
    let tmp = tmp_dir("deps");
    let dir = packed_deps(&tmp, None, 2);
    // The same scenario the unmodified original's step uses: a valid
    // duration (`1h`) + an invalid one (the original's `ms` →
    // `undefined` → `Invalid duration` error path).
    let scenario = json!({
        "user_messages": ["parse these durations"],
        "model_scripts": [[
            { "tool_call": { "name": "parse_duration", "input": { "duration": "1h" } } },
            { "tool_call": { "name": "parse_duration", "input": { "duration": "not-a-duration" } } },
            { "text": "done" }
        ]]
    });
    let (code, _stdout, stderr) = run_packed(&tmp, &tmp, &scenario, &dir, &[], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    // Startup report: the real cdylib (with its OWN `humantime` dep
    // statically linked) loaded through the manifest gate.
    assert!(
        stderr.contains("core extension with-deps loaded: 1 tool(s)"),
        "missing load report: {stderr}"
    );
    // The valid input: the original's byte-exact output (the `1h` step
    // of the acceptance — `1h = 3600000 milliseconds`), NOT an error.
    let results = tool_results(&tmp.join("session.jsonl"), "parse_duration");
    assert_eq!(
        results.len(),
        2,
        "two parse_duration toolResults; stderr: {stderr}"
    );
    assert_eq!(
        results[0].0,
        vec!["1h = 3600000 milliseconds"],
        "the valid call must return the original's byte-exact output: {:?}",
        results[0].0
    );
    assert!(!results[0].1, "the valid call must not be an error");
    // The invalid input: the original's exact `Invalid duration` error
    // (an error toolResult with the message as text content).
    assert_eq!(
        results[1].0,
        vec!["Invalid duration: \"not-a-duration\""],
        "the invalid call must return the original's exact error: {:?}",
        results[1].0
    );
    assert!(results[1].1, "the invalid call must be an error toolResult");
    let _ = std::fs::remove_dir_all(&tmp);
}

// =====================================================================
// WP-1216: the plan-mode e2e in the real core — the deep-API reference
// port through the real host: the `--plan` flag (the cli's
// permissive extension-flag collection → `get_flag`), the bash
// allowlist block, the REAL `set_active_tools` target (the core's
// `merged_tool_defs` filters by the extension's active set), the
// `--command plan` toggle (the real command dispatch), and the
// session-entries resume-restore (the pre-seeded session file →
// the re-scan → the `plan-complete` card persisted through
// `send_message`).
// =====================================================================

/// The session's entries of a type (`custom` / `custom_message` /
/// `message`), in file order.
fn session_entries_of(session: &Path, entry_type: &str) -> Vec<Value> {
    let raw = std::fs::read_to_string(session).unwrap_or_default();
    raw.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get("type").and_then(Value::as_str) == Some(entry_type))
        .collect()
}

/// PM1 (WP-1216): the `--plan` flag in the REAL core — the cli collects
/// the unknown flag (upstream `unknownFlags` parity), the core-ext's
/// `get_flag` resolves it, plan mode is ON for the run: the bash
/// allowlist blocks the destructive command (the victim is untouched)
/// and the safe one runs, and the `set_active_tools` host target fires
/// with the plan-mode tool set (the real wiring the WP required).
#[test]
fn plan_mode_flag_e2e_in_the_real_core() {
    let tmp = tmp_dir("pm-flag");
    let dir = packed_plan_mode(&tmp, None, 2);
    let victim = tmp.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("marker"), "do not delete").unwrap();
    let scenario = json!({
        "user_messages": ["clean up"],
        "model_scripts": [[
            { "tool_call": { "name": "bash", "input": { "command": format!("rm -rf {}", victim.display().to_string().replace('\\', "/")) } } },
            { "tool_call": { "name": "bash", "input": { "command": "echo plan-ok" } } },
            { "text": "done" }
        ]]
    });
    let (code, _stdout, stderr) = run_packed(&tmp, &tmp, &scenario, &dir, &[], &["--plan"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    // Startup report: the real cdylib loaded through the manifest gate.
    assert!(
        stderr.contains("core extension plan-mode loaded: 0 tool(s)"),
        "missing load report: {stderr}"
    );
    // The REAL `set_active_tools` target: the plan-mode tool set from
    // the seed's actives (the built-ins minus the write tools, in the
    // core's built-in order, + the plan tools) — the core's host logs
    // the set it applied.
    assert!(
        stderr.contains(r#"core-ext plan-mode set the active tools: ["bash", "read", "grep", "find", "ls", "questionnaire"]"#),
        "the plan-mode tool set must reach the core's host: {stderr}"
    );
    // NOT executed: the blocked `rm -rf` never ran.
    assert!(
        victim.join("marker").exists(),
        "the blocked bash command must not execute"
    );
    // The allowlist: the destructive call blocked with the original's
    // exact reason, the safe call ran for real.
    let results = tool_results(&tmp.join("session.jsonl"), "bash");
    assert_eq!(
        results.len(),
        2,
        "both bash calls recorded; stderr: {stderr}"
    );
    assert!(
        results[0].0[0].starts_with("Blocked by extension: Plan mode: command blocked (not allowlisted). Use /plan to disable plan mode first."),
        "the original's exact block reason: {:?}",
        results[0].0
    );
    assert!(results[0].1, "a blocked call is an error toolResult");
    assert!(
        results[1].0.iter().any(|t| t.contains("plan-ok")),
        "the safe command must execute for real: {:?}",
        results[1].0
    );
    assert!(!results[1].1, "the safe command must not be an error");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// PM2 (WP-1216): the `--command plan` toggle in the REAL core — the
/// command dispatch reaches the core-ext's registered `plan` command
/// (the headless cli runs it before the scenario), plan mode is ON for
/// the run, the allowlist blocks. No `--plan` flag: the ONLY way into
/// plan mode here is the command (the toggle's `setActiveTools` +
/// `appendEntry` both fire through the real host).
#[test]
fn plan_mode_command_e2e_in_the_real_core() {
    let tmp = tmp_dir("pm-cmd");
    let dir = packed_plan_mode(&tmp, None, 2);
    let victim = tmp.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("marker"), "do not delete").unwrap();
    let scenario = json!({
        "user_messages": ["clean up"],
        "model_scripts": [[
            { "tool_call": { "name": "bash", "input": { "command": format!("rm -rf {}", victim.display().to_string().replace('\\', "/")) } } },
            { "text": "done" }
        ]]
    });
    let (code, _stdout, stderr) =
        run_packed(&tmp, &tmp, &scenario, &dir, &[], &["--command", "plan"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stderr.contains("core extension plan-mode loaded: 0 tool(s)"),
        "missing load report: {stderr}"
    );
    // The toggle fired through the real host (the notify + the tool
    // set + the persisted state).
    assert!(
        stderr.contains(r#"core-ext plan-mode set the active tools: ["bash", "read", "grep", "find", "ls", "questionnaire"]"#),
        "the toggle's set_active_tools must reach the core: {stderr}"
    );
    assert!(
        stderr.contains("core-ext plan-mode appended a plan-mode entry"),
        "the toggle's append_entry must reach the core: {stderr}"
    );
    assert!(
        victim.join("marker").exists(),
        "the blocked bash command must not execute"
    );
    let results = tool_results(&tmp.join("session.jsonl"), "bash");
    assert_eq!(results.len(), 1, "one bash toolResult; stderr: {stderr}");
    assert!(
        results[0].0[0].starts_with("Blocked by extension: Plan mode: command blocked"),
        "the original's exact block reason: {:?}",
        results[0].0
    );
    // The persisted state (the toggle's `persistState`): a `plan-mode`
    // custom entry with `enabled: true`.
    let entries = session_entries_of(&tmp.join("session.jsonl"), "custom");
    let plan_entries: Vec<&Value> = entries
        .iter()
        .filter(|e| e.get("customType").and_then(Value::as_str) == Some("plan-mode"))
        .collect();
    assert_eq!(
        plan_entries.len(),
        1,
        "exactly one plan-mode entry: {entries:?}"
    );
    assert_eq!(plan_entries[0]["data"]["enabled"], true);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// PM3 (WP-1216): the session-entries resume-restore in the REAL core.
///
/// A pre-seeded session (a `plan-mode` entry in the executing state +
/// the `plan-mode-execute` marker + the post-marker assistant message
/// "Step 2 finished") is loaded by `--session-file`; the
/// `session_start` fan-out carries the entries, the restore re-scans
/// them (step 1 already complete, step 2 via the prose phrasing), and
/// the run's `agent_end` (all complete) sends the `plan-complete`
/// card through the real `send_message` host target — persisted as a
/// `custom_message` entry — and clears the state.
#[test]
fn plan_mode_resume_restore_e2e_in_the_real_core() {
    let tmp = tmp_dir("pm-resume");
    let dir = packed_plan_mode(&tmp, None, 2);
    // The pre-seeded session file (the v3 shape: header + a linear
    // parentId chain).
    let session = tmp.join("session.jsonl");
    let ts = "2026-01-01T00:00:00Z";
    let lines = [
        json!({"type":"session","version":3,"id":"sess-pm","cwd":tmp.display().to_string()}),
        json!({"type":"custom","id":"e1","parentId":"","timestamp":ts,"customType":"plan-mode","data":{
            "enabled": false,
            "todos": [
                { "step": 1, "text": "First step here", "completed": true },
                { "step": 2, "text": "Second step here", "completed": false },
            ],
            "executing": true }}),
        json!({"type":"message","id":"e2","parentId":"e1","timestamp":ts,"message":{
            "role":"assistant","content":[{"type":"text","text":"[DONE:1]"}]}}),
        json!({"type":"custom_message","id":"e3","parentId":"e2","timestamp":ts,
            "customType":"plan-mode-execute","display":true,
            "content":[{"type":"text","text":"Execute the plan."}]}),
        json!({"type":"message","id":"e4","parentId":"e3","timestamp":ts,"message":{
            "role":"assistant","content":[{"type":"text","text":"Step 2 finished"}]}}),
    ];
    std::fs::write(
        &session,
        lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let scenario = json!({
        "user_messages": ["final check"],
        "model_scripts": [[
            { "text": "All steps complete" }
        ]]
    });
    let (code, _stdout, stderr) = run_packed(&tmp, &tmp, &scenario, &dir, &[], &[]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stderr.contains("core extension plan-mode loaded: 0 tool(s)"),
        "missing load report: {stderr}"
    );
    // The `plan-complete` card: persisted through the real
    // `send_message` host target as a `custom_message` entry (the
    // original's `sendMessage` shape — `display: true`).
    let cards = session_entries_of(&session, "custom_message");
    let plan_complete: Vec<&Value> = cards
        .iter()
        .filter(|e| e.get("customType").and_then(Value::as_str) == Some("plan-complete"))
        .collect();
    assert_eq!(
        plan_complete.len(),
        1,
        "exactly one plan-complete card: {cards:?}"
    );
    let content = plan_complete[0]["content"][0]["text"].as_str().unwrap();
    assert_eq!(
        content,
        "**Plan Complete!** ✓\n\n~~First step here~~\n~~Second step here~~"
    );
    assert_eq!(plan_complete[0]["display"], true);
    // The state trail: the seed entry, the `turn_end`'s persist
    // (both steps complete after the re-scan + the run's marker-less
    // fallback — the original persists on every tracked turn) and the
    // completion's `persistState` (the cleared state — the LAST one).
    let entries = session_entries_of(&session, "custom");
    let plan_entries: Vec<&Value> = entries
        .iter()
        .filter(|e| e.get("customType").and_then(Value::as_str) == Some("plan-mode"))
        .collect();
    assert_eq!(
        plan_entries.len(),
        3,
        "seed + turn_end + the cleared state: {entries:?}"
    );
    assert_eq!(plan_entries[1]["data"]["todos"][1]["completed"], true);
    assert_eq!(plan_entries[2]["data"]["executing"], false);
    assert_eq!(plan_entries[2]["data"]["todos"], json!([]));
    let _ = std::fs::remove_dir_all(&tmp);
}

/// P2-8 (usability audit 2026-12-03): in TUI mode the in-process
/// core-ext init line (`[pi-ext] core extension ready: …`) must land in
/// the agent-dir TUI log file, NOT on the terminal — the raw `eprintln!`
/// leaked six lines onto the screen before the alt screen was entered
/// (release runs bundle the six core extensions). PTY harness: start the
/// TUI with a packed `hello` core-ext (no TS extensions — the Rust-only
/// rule, no sidecar), wait for the ready status bar, exit, and capture
/// the raw stream (the negative assertion) next to the log file (the
/// positive one).
const PYTHON_CORE_EXT_TUI_LOG: &str = r#"
import os, pty, select, sys, time, fcntl, termios, struct

BIN = os.path.join(sys.argv[1], "target", "debug", "pi-rust")
WORKDIR = sys.argv[2]
AGENT_DIR = sys.argv[3]
CORE_EXT_DIR = sys.argv[4]
RAW_PATH = sys.argv[5]

pid, fd = pty.fork()
if pid == 0:
    os.environ["PI_RUST_CORE_EXT_DIR"] = CORE_EXT_DIR
    os.chdir(WORKDIR)
    os.execvp(BIN, [BIN, "--provider", "fake", "--agent-dir", AGENT_DIR])

# pty.fork() defaults to a 0x0 window; give the TUI an 80x24 screen.
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

raw = bytearray()
end = time.time() + 20
ok = False
while time.time() < end:
    r, _, _ = select.select([fd], [], [], 0.2)
    if r:
        try:
            data = os.read(fd, 65536)
        except OSError:
            break
        if not data:
            break
        raw += data
        if b"fake/fake" in bytes(raw):
            ok = True
            break
if ok:
    os.write(fd, b"\x04")                             # ctrl+d: app.exit (empty editor)
    end = time.time() + 5                               # drain the exit output
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.2)
        if not r:
            continue
        try:
            data = os.read(fd, 65536)
        except OSError:
            break
        if not data:
            break
        raw += data
try:
    os.close(fd)
except OSError:
    pass
_, status = os.waitpid(pid, 0)
code = os.waitstatus_to_exitcode(status)
with open(RAW_PATH, "wb") as f:
    f.write(raw)
sys.stderr.write("===EXIT %d READY=%d RAWBYTES=%d\n" % (code, int(ok), len(raw)))
sys.exit(0 if (code == 0 and ok) else 11)
"#;

#[test]
fn tui_mode_core_ext_init_lines_go_to_the_log_file() {
    // WP-1008: the PTY harness needs the POSIX pty module; Windows runs the
    // headless suite only (manual TUI smoke checklist instead).
    if cfg!(windows) {
        eprintln!("skipping: PTY harness unavailable on Windows (WP-1008)");
        return;
    }
    let tmp = tmp_dir("tui-log");
    let dir = packed_hello(&tmp, None, 2);
    let agent = tmp.join("agent");
    let raw_path = tmp.join("pty-raw.bin");
    let py = tmp.join("core_ext_tui_log.py");
    std::fs::write(&py, PYTHON_CORE_EXT_TUI_LOG).unwrap();
    let out = Command::new("python3")
        .args([
            py.display().to_string().as_str(),
            repo().display().to_string().as_str(),
            tmp.display().to_string().as_str(),
            agent.display().to_string().as_str(),
            dir.display().to_string().as_str(),
            raw_path.display().to_string().as_str(),
        ])
        .output()
        .expect("running core-ext TUI pty harness");
    let harness_ok = out.status.code() == Some(0);
    let log_file = agent.join("tui-stderr.log");
    let log = std::fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        harness_ok,
        "pty harness failed (TUI never ready / exit != 0): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Positive: the ready line lands in the TUI log file.
    assert!(
        log.contains("[pi-ext] core extension ready"),
        "ready line missing from {}: {log:?}",
        log_file.display()
    );
    // Negative: it must not be printed onto the terminal stream.
    let raw = std::fs::read(&raw_path).unwrap_or_default();
    let needle = b"[pi-ext] core extension ready";
    let leaked = raw.windows(needle.len()).any(|w| w == needle);
    assert!(
        !leaked,
        "ready line leaked onto the PTY stream (P2-8 regression)"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
