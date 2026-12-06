//! E5S18 (audit P0-1): the first-run gate e2e — a fresh install (the
//! DEFAULT agent dir without settings.json/auth.json) must not silently
//! boot into the `fake` echo model.
//!
//! The default agent dir is `~/.pi/agent` — the tests point `HOME` at a
//! temp dir so the gate fires hermetically (and `PI_CODING_AGENT_DIR` is
//! removed: an agent-dir override is never fresh-gated, upstream parity).

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pi-rust")
}

fn home(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pi-rust-first-run-home-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn spawn(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .args(args)
        .env("HOME", home)
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .expect("spawning pi-rust")
}

fn combined(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A fresh non-interactive run without a configured model fails with a
/// typed, actionable error (names `auth login` / `settings.json` /
/// `--provider`) instead of echoing.
#[test]
fn fresh_noninteractive_run_fails_actionable() {
    let home = home("error");
    let out = spawn(&home, &["--prompt", "hello"]);
    assert!(
        !out.status.success(),
        "the fresh run must fail: {}",
        combined(&out)
    );
    let c = combined(&out);
    for needle in ["auth login", "settings.json", "--provider", "fake"] {
        assert!(c.contains(needle), "missing `{needle}` in:\n{c}");
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// An explicit `--provider fake` is a made choice — the run proceeds.
#[test]
fn fresh_noninteractive_explicit_fake_runs() {
    let home = home("explicit-fake");
    let out = spawn(&home, &["--prompt", "hello-fake", "--provider", "fake"]);
    assert!(
        out.status.success(),
        "explicit --provider fake must run: {}",
        combined(&out)
    );
    assert!(
        combined(&out).contains("hello-fake"),
        "the fake model echoes the prompt\n{}",
        combined(&out)
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A custom agent dir (hermetic runs, test suites) is never fresh-gated.
#[test]
fn custom_agent_dir_is_never_gated() {
    let home = home("custom-dir");
    let agent = home.join("agent");
    let out = spawn(
        &home,
        &["--prompt", "hi", "--agent-dir", &agent.to_string_lossy()],
    );
    assert!(
        out.status.success(),
        "a fresh CUSTOM agent dir keeps the fake default: {}",
        combined(&out)
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A migrating pi user (existing settings.json) is unaffected — no gate.
#[test]
fn existing_settings_skip_the_gate() {
    let home = home("migrating");
    let agent = home.join(".pi").join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(agent.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
    let out = spawn(&home, &["--prompt", "hi"]);
    assert!(
        out.status.success(),
        "a migrating install must not be gated: {}",
        combined(&out)
    );
    let _ = std::fs::remove_dir_all(&home);
}

// The interactive wizard's gate + persistence are unit-tested in
// `src/first_run.rs` (fresh gate, the settings.json write, the config
// loader accepting it); the key-driven terminal loop is a raw crossterm
// wizard with no async surface — its smoke is the manual PTY check
// recorded in docs/epics.md (E5S18), not an e2e here.
