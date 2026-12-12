//! WP-1217 e2e: `pi-rust ext new <name>` (the scaffolding command) —
//! the E1S5 acceptance: the scaffolded extension **compiles and passes
//! the extension test harness out of the box** (scaffold → build →
//! harness green).
//!
//! CI budget: the scaffolded crate builds against the checkout's
//! `pi-ext` (the path dependency `ext new` writes — passed EXPLICITLY
//! via `--pi-ext`, so the e2e is green under any `CARGO_TARGET_DIR`,
//! not just the checkout default) with `CARGO_TARGET_DIR` pointed at the
//! workspace's target dir — and `ext new` copied the workspace's
//! `Cargo.lock` (filtered to the scaffold's dependency closure)
//! into the scaffold (pinned versions, same compiled
//! artifacts). So only the scaffold's own binary + harness compile;
//! `pi-ext` and its dependency tree are reused from the workspace build
//! that ran before this job (seconds, not a cold dependency download).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Recursively copy a directory tree (the staged pi-ext sources — small,
/// but the copy must not follow into anything the checkout carries).
fn copy_dir(src: &Path, dst: &Path) {
    if src.is_dir() {
        fs::create_dir_all(dst).expect("creating dir");
        for e in fs::read_dir(src).expect("reading dir") {
            let e = e.expect("dir entry");
            copy_dir(&e.path(), &dst.join(e.file_name()));
        }
    } else {
        fs::copy(src, dst).expect("copying file");
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The checkout's `pi-ext` crate — the e2e passes it explicitly via
/// `--pi-ext` so the command works under any `CARGO_TARGET_DIR` (the
/// binary's own source tree only resolves when the target dir is the
/// checkout default).
fn pi_ext_path() -> PathBuf {
    repo_root().join("pi-ext")
}

/// A per-test temp dir (best-effort removed on drop — the normal path
/// must not leak; a crash mid-test may, which is acceptable for a
/// test). Only ever removes its own dir — NEVER the shared
/// `CARGO_TARGET_DIR` the scaffold's build reuses.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-ext-new-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&d).expect("creating tmp dir");
        TempDir(d)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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
    let out = ext_new(
        &[
            name,
            "--dir",
            &dir.to_string_lossy(),
            "--pi-ext",
            &pi_ext_path().to_string_lossy(),
        ],
        dir,
    );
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
    let d = TempDir::new("tree");
    let e = scaffold("scaffolded-ext", d.path());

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
    // The checkout's lock was copied, filtered to the scaffold's
    // dependency closure: pinned versions, standalone-correct (no
    // workspace-member entries), and v3 so older cargo can read it
    // (the workspace lock is v4 — cargo < 1.78 rejects it outright).
    let lock = fs::read_to_string(e.join("Cargo.lock")).unwrap();
    assert!(lock.contains("version = 3"), "lock version: {lock}");
    assert!(lock.contains("name = \"pi-ext\""), "lock keeps pi-ext");
    assert!(
        lock.contains("name = \"serde_json\""),
        "lock keeps serde_json"
    );
    assert!(
        !lock.contains("name = \"pi-rust\""),
        "no workspace members: {lock}"
    );

    let manifest = fs::read_to_string(e.join("pi-ext.toml")).unwrap();
    assert!(manifest.contains("name = \"scaffolded-ext\""));
    assert!(manifest.contains("bin = \"target/release/scaffolded-ext\""));

    let cargo = fs::read_to_string(e.join("Cargo.toml")).unwrap();
    // The pi-ext path dependency resolves (passed explicitly via
    // `--pi-ext`, so it is the checkout's pi-ext under any
    // CARGO_TARGET_DIR).
    let dep = cargo
        .lines()
        .find(|l| l.starts_with("pi-ext = { path = "))
        .unwrap();
    let path = dep
        .split('"')
        .nth(1)
        .expect("path value")
        .replace('/', std::path::MAIN_SEPARATOR_STR);
    let dep_path = Path::new(&path).join("Cargo.toml");
    assert!(dep_path.is_file(), "pi-ext path: {path}");
    assert_eq!(
        dep_path,
        pi_ext_path().join("Cargo.toml"),
        "the explicit --pi-ext (the checkout's pi-ext) is what was written"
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
    let d = TempDir::new("bad");
    let dir = d.path().to_string_lossy().into_owned();
    // No name.
    let out = ext_new(&[], d.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage"));
    // A name must start with a letter.
    let out = ext_new(&["1bad"], d.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid extension name"));
    // Two positionals.
    let out = ext_new(&["a", "b"], d.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unexpected argument"));
    // A bogus --pi-ext.
    let out = ext_new(&["ok-name", "--pi-ext", "/nonexistent/pi-ext"], d.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not a crate"));

    // Existing (non-empty) dir is refused (no overwrite).
    let e = scaffold("dup-ext", d.path());
    let out = ext_new(
        &[
            "dup-ext",
            "--dir",
            &dir,
            "--pi-ext",
            &pi_ext_path().to_string_lossy(),
        ],
        d.path(),
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"));
    let _ = e;
}

/// A NON-EMPTY target dir is refused even without a `Cargo.toml` (the
/// clobber shapes the old `Cargo.toml.exists()` guard missed): a
/// prebuilt Rust extension (`pi-ext.toml` + `bin/` — legitimate, since
/// the core never builds) and a TS extension (`index.ts`, no
/// `pi-ext.toml`). The existing files must survive byte-for-byte —
/// including that the scaffold writes NOTHING into the dir (no manifest
/// injection, which discovery would let win over the TS entry). An
/// EMPTY dir stays a valid scaffold target.
#[test]
fn scaffold_refuses_non_empty_dir_without_cargo_toml() {
    let d = TempDir::new("refuse");
    let dir = d.path().to_string_lossy().into_owned();
    let pi_ext = pi_ext_path().to_string_lossy().into_owned();

    // Shape A: a prebuilt Rust extension (manifest + bin, no
    // Cargo.toml).
    let a = d.path().join("prebuilt");
    fs::create_dir_all(a.join("bin")).unwrap();
    let a_manifest = "name = \"prebuilt\"\nbin = \"bin/prebuilt\"\n";
    let a_bin = "#!/bin/sh\necho prebuilt\n";
    fs::write(a.join("pi-ext.toml"), a_manifest).unwrap();
    fs::write(a.join("bin").join("prebuilt"), a_bin).unwrap();

    // Shape B: a TS extension (index.ts, no pi-ext.toml).
    let b = d.path().join("tsext");
    fs::create_dir_all(&b).unwrap();
    let b_ts = "export const name = 'tsext';\n";
    fs::write(b.join("index.ts"), b_ts).unwrap();

    let mut errs = Vec::new();
    for e in [&a, &b] {
        let name = e.file_name().unwrap().to_string_lossy().into_owned();
        let out = ext_new(&[&name, "--dir", &dir, "--pi-ext", &pi_ext], d.path());
        assert!(
            !out.status.success(),
            "must refuse the non-empty dir {name}"
        );
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(err.contains("not empty"), "{err}");
        assert!(err.contains(&name), "names the dir: {err}");
        errs.push(err);
    }
    // The refusal names what is actually there.
    assert!(errs[0].contains("pi-ext.toml"), "{}", errs[0]);
    assert!(errs[1].contains("index.ts"), "{}", errs[1]);
    // The existing files are untouched — content byte-for-byte, and the
    // scaffold wrote nothing into either dir.
    assert_eq!(
        fs::read_to_string(a.join("pi-ext.toml")).unwrap(),
        a_manifest,
        "manifest clobbered"
    );
    assert_eq!(
        fs::read_to_string(a.join("bin").join("prebuilt")).unwrap(),
        a_bin,
        "bin clobbered"
    );
    assert!(!a.join("Cargo.toml").exists(), "no Cargo.toml injected");
    assert_eq!(
        fs::read_to_string(b.join("index.ts")).unwrap(),
        b_ts,
        "index.ts clobbered"
    );
    assert!(
        !b.join("pi-ext.toml").exists(),
        "no manifest injected (discovery would let it win)"
    );

    // An empty dir is still a valid scaffold target.
    let c = d.path().join("empty");
    fs::create_dir_all(&c).unwrap();
    let out = ext_new(&["empty", "--dir", &dir, "--pi-ext", &pi_ext], d.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(c.join("Cargo.toml").is_file());
}

/// The E1S5 acceptance: `ext new` → `cargo build` → the scaffold's own
/// harness (`cargo test`) green — out of the box.
#[test]
fn scaffold_builds_and_harness_green() {
    let d = TempDir::new("e2e");
    let e = scaffold("e2e-ext", d.path());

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

/// E5S19: the staged INSTALL layout — the binary, the `pi-ext/` sources
/// and `Cargo.lock` next to it (what the release tarball packs, see
/// `.github/workflows/release.yml`), and NO checkout inside the layout.
/// `ext new` run from the staged binary (no `--pi-ext`) with cwd OUTSIDE
/// the prefix — a decoy `pi-ext/` sits in the cwd — must resolve pi-ext
/// from the installed layout (`src/ext_new.rs`, the current_exe branch):
/// only that branch can reach the prefix, so a regression there reddens
/// the path-dep assertion (the decoy wins the cwd walk). The scaffolded
/// `cargo test` harness passes — Rust extension authoring without cloning
/// the repo.
#[test]
fn scaffold_from_installed_layout_e2e() {
    let d = TempDir::new("install");
    let prefix = d.path().join("pi-rust-9.9.9-x86_64-unknown-linux-gnu");
    fs::create_dir_all(&prefix).unwrap();

    // Stage the binary INSIDE the prefix — the installed-layout resolution
    // keys off the running binary's own directory (current_exe), so the
    // test binary (which lives in the checkout's target/) would resolve
    // the checkout instead. Hardlink when possible (the debug binary is
    // ~140 MB), copy otherwise (cross-device).
    let staged_bin = prefix.join("pi-rust");
    let real_bin = Path::new(env!("CARGO_BIN_EXE_pi-rust"));
    if fs::hard_link(real_bin, &staged_bin).is_err() {
        fs::copy(real_bin, &staged_bin).unwrap();
    }

    // Stage the pi-ext sources + the workspace lock — exactly what the
    // release pipeline packs next to the binary.
    copy_dir(&pi_ext_path(), &prefix.join("pi-ext"));
    fs::copy(repo_root().join("Cargo.lock"), prefix.join("Cargo.lock")).unwrap();

    let out_dir = d.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();
    // Decoy in the cwd: a `pi-ext/` right where `ext new` runs. If the
    // installed-layout branch (current_exe) ever regresses, the cwd-walk
    // fallback finds THIS instead and the path-dep assertion below goes
    // red — the installed layout must win over the cwd walk.
    let decoy = out_dir.join("pi-ext");
    fs::create_dir_all(&decoy).unwrap();
    fs::write(decoy.join("Cargo.toml"), "# decoy — must NOT win\n").unwrap();

    // `ext new` from the staged binary, cwd OUTSIDE the prefix, no
    // `--pi-ext`: only the installed-layout branch can resolve; the
    // scaffold lands outside the prefix (a user scaffolds wherever they
    // are).
    let out = Command::new(&staged_bin)
        .args(["ext", "new", "installed-ext", "--dir"])
        .arg(&out_dir)
        .current_dir(&out_dir)
        .output()
        .expect("spawning the staged pi-rust");
    assert!(
        out.status.success(),
        "scaffold from the install layout failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let e = out_dir.join("installed-ext");
    // The path dependency points at the SHIPPED pi-ext sources — not the
    // decoy in the cwd (the installed layout outranks the cwd walk) and
    // not the checkout (none is in the layout).
    let cargo = fs::read_to_string(e.join("Cargo.toml")).unwrap();
    let dep = cargo
        .lines()
        .find(|l| l.starts_with("pi-ext = { path = "))
        .expect("pi-ext path dep");
    let path = dep
        .split('"')
        .nth(1)
        .expect("path value")
        .replace('/', std::path::MAIN_SEPARATOR_STR);
    assert_eq!(
        Path::new(&path),
        prefix.join("pi-ext"),
        "pi-ext resolves to the shipped sources: {dep}"
    );
    // The shipped lock was copied into the scaffold and filtered (the
    // existing ext_new filtering: v3, dependency closure, no workspace
    // members).
    let lock = fs::read_to_string(e.join("Cargo.lock")).unwrap();
    assert!(lock.contains("version = 3"), "lock re-emitted at v3");
    assert!(lock.contains("name = \"pi-ext\""), "lock keeps pi-ext");
    assert!(
        !lock.contains("name = \"pi-rust\""),
        "no workspace members: {lock}"
    );

    // The acceptance: the scaffolded `cargo test` harness passes from the
    // install prefix — the only pi-ext in play is the staged copy. Shared
    // target dir: the registry deps reuse the workspace build; the path
    // dep differs from the checkout's, so pi-ext itself recompiles.
    let test = cargo_in(&e, &["test"]);
    let stdout = String::from_utf8_lossy(&test.stdout).into_owned();
    assert!(
        test.status.success(),
        "scaffold harness failed from the install layout:\n{stdout}\n{}",
        String::from_utf8_lossy(&test.stderr)
    );
    assert!(
        stdout.contains("test result: ok. 5 passed"),
        "expected 5 harness tests, got:\n{stdout}"
    );
}
