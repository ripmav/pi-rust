//! WP-1217 e2e: `pi-rust ext new <name>` (the scaffolding command) —
//! the E1S5 acceptance: the scaffolded extension **compiles and passes
//! the extension test harness out of the box** (scaffold → build →
//! harness green).
//!
//! CI budget: the scaffolded crate builds against the checkout's
//! `pi-ext` (the path dependency `ext new` writes, auto-detected from
//! the binary's own source tree) with `CARGO_TARGET_DIR` pointed at the
//! workspace's target dir — and `ext new` copied the workspace's
//! `Cargo.lock` into the scaffold (pinned versions, same compiled
//! artifacts). So only the scaffold's own binary + harness compile;
//! `pi-ext` and its dependency tree are reused from the workspace build
//! that ran before this job (seconds, not a cold dependency download).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pi-rust-ext-new-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&d).expect("creating tmp dir");
    d
}

fn ext_new(args: &[&str], cwd: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pi-rust"))
        .args(["ext", "new"])
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("spawning pi-rust ext new")
}

/// Scaffold `<name>` into `<dir>` via the real command; returns the
/// scaffolded dir (asserts success).
fn scaffold(name: &str, dir: &Path) -> PathBuf {
    let out = ext_new(&[name, "--dir", &dir.to_string_lossy()], dir);
    assert!(
        out.status.success(),
        "scaffold failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    dir.join(name)
}

/// `cargo <args>` in `dir`, sharing the workspace's target dir (see the
/// CI budget note above; cargo's own file lock serializes the build with
/// the other e2e ensure-builds in the shared target).
fn cargo_in(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("cargo")
        .args(args)
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", repo_root().join("target"))
        .output()
        .expect("spawning cargo")
}

/// The scaffold writes a complete, standalone extension crate: the
/// crate files, the discovery manifest (the exact keys
/// `src/discovery.rs` accepts) and the harness.
#[test]
fn scaffold_writes_a_working_tree() {
    let d = tmp("tree");
    let e = scaffold("scaffolded-ext", &d);

    for f in [
        "Cargo.toml",
        "pi-ext.toml",
        "src/main.rs",
        "tests/harness.rs",
        "README.md",
        ".gitignore",
    ] {
        assert!(e.join(f).is_file(), "missing {f}");
    }
    // The checkout's Cargo.lock was copied (pinned dependency versions).
    assert!(e.join("Cargo.lock").is_file(), "missing Cargo.lock");

    let manifest = fs::read_to_string(e.join("pi-ext.toml")).unwrap();
    assert!(manifest.contains("name = \"scaffolded-ext\""));
    assert!(manifest.contains("bin = \"target/release/scaffolded-ext\""));

    let cargo = fs::read_to_string(e.join("Cargo.toml")).unwrap();
    // The pi-ext path dependency resolves (auto-detected from the
    // binary's own source tree).
    let dep = cargo
        .lines()
        .find(|l| l.starts_with("pi-ext = { path = "))
        .unwrap();
    let path = dep
        .split('"')
        .nth(1)
        .expect("path value")
        .replace('/', std::path::MAIN_SEPARATOR_STR);
    assert!(
        Path::new(&path).join("Cargo.toml").is_file(),
        "pi-ext path: {path}"
    );
    // Standalone: detached from any enclosing workspace.
    assert!(cargo.contains("[workspace]"));

    // The three API shapes + the user-target entry.
    let main = fs::read_to_string(e.join("src/main.rs")).unwrap();
    for needle in [
        "register_tool",
        "register_command",
        "on_session_start",
        "pi_ext::process::run(Ext)",
    ] {
        assert!(main.contains(needle), "main.rs missing {needle}");
    }

    // The harness drives the binary by its CARGO_BIN_EXE name.
    let harness = fs::read_to_string(e.join("tests/harness.rs")).unwrap();
    assert!(harness.contains("CARGO_BIN_EXE_scaffolded-ext"));
}

/// Typed errors: missing/invalid name, a second positional, an existing
/// dir, a bogus `--pi-ext`.
#[test]
fn scaffold_rejects_bad_input() {
    let d = tmp("bad");
    // No name.
    let out = ext_new(&[], &d);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage"));
    // A name must start with a letter.
    let out = ext_new(&["1bad"], &d);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid extension name"));
    // Two positionals.
    let out = ext_new(&["a", "b"], &d);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unexpected argument"));
    // A bogus --pi-ext.
    let out = ext_new(&["ok-name", "--pi-ext", "/nonexistent/pi-ext"], &d);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not a crate"));

    // Existing dir is refused (no overwrite).
    let e = scaffold("dup-ext", &d);
    let out = ext_new(&["dup-ext", "--dir", &d.to_string_lossy()], &d);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"));
    let _ = e;
}

/// The E1S5 acceptance: `ext new` → `cargo build` → the scaffold's own
/// harness (`cargo test`) green — out of the box.
#[test]
fn scaffold_builds_and_harness_green() {
    let d = tmp("e2e");
    let e = scaffold("e2e-ext", &d);

    // The scaffold compiles out of the box (debug; the shared target
    // dir reuses the workspace's pi-ext artifacts — see the CI budget
    // note above).
    let build = cargo_in(&e, &["build"]);
    assert!(
        build.status.success(),
        "scaffold build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // The extension's own harness is green out of the box.
    let test = cargo_in(&e, &["test"]);
    let stdout = String::from_utf8_lossy(&test.stdout).into_owned();
    assert!(
        test.status.success(),
        "scaffold harness failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&test.stderr)
    );
    assert!(
        stdout.contains("test result: ok. 5 passed"),
        "expected 5 harness tests, got:\n{stdout}"
    );
}
