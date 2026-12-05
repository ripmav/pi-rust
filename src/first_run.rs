//! E5S18 (audit P0-1): the first-run experience — a fresh install must
//! not silently boot into the `fake` echo model.
//!
//! Upstream counterpart: `U/src/cli/startup-ui.ts` (`shouldRunFirstTimeSetup`)
//! + `U/src/modes/interactive/components/first-time-setup.ts` (theme step)
//! + `login-dialog.ts` (provider step). Documented divergences:
//! - no "system" theme option (pi-rust v0 themes are dark/light only),
//! - no analytics opt-in step (pi-rust has no analytics),
//! - the provider step points at the `auth login <provider>` subcommand
//!   instead of running a login inline,
//! - upstream gates the flow on the official distribution + the
//!   `PI_EXPERIMENTAL` flag; pi-rust shows it on every fresh DEFAULT
//!   agent-dir start (that IS the product here).
//!
//! The gate (upstream parity on the agent dir): only the DEFAULT agent
//! dir counts (no `--agent-dir`, no `$PI_CODING_AGENT_DIR`, no
//! `--isolated`) — hermetic/test agent dirs never prompt, mirroring
//! upstream's `ENV_AGENT_DIR` skip. Fresh = the dir has neither
//! `settings.json` nor `auth.json`; a migrating pi user (either file
//! present) is unaffected.
use std::io::Write;
use std::path::Path;

use crossterm::event::{self, Event as TermEvent, KeyCode, KeyModifiers};
use crossterm::terminal;

/// The first-run gate: the default agent dir exists and has neither
/// `settings.json` nor `auth.json`.
pub fn is_fresh_default_install(agent_dir: &Path, is_default_dir: bool) -> bool {
    is_default_dir
        && !agent_dir.join("settings.json").exists()
        && !agent_dir.join("auth.json").exists()
}

/// What the flow decided (`None` = the user skipped; nothing is written
/// and the flow repeats on the next start — upstream `onCancel`).
pub struct FirstRunOutcome {
    /// The chosen theme (step 1 always completes before step 2).
    pub theme: String,
    /// The user explicitly picked the fake test model (step 2).
    pub fake_chosen: bool,
}

const THEME_OPTIONS: [&str; 2] = ["Dark", "Light"];
const MODEL_OPTIONS: [&str; 3] = [
    "Set up a real provider (show instructions)",
    "Use the fake test model",
    "Skip for now",
];

/// Run the two-step wizard (theme → model) on the terminal. Blocking:
/// raw mode on/off around the loop, plain-screen repaints (the TUI's
/// alt screen wipes the drawings when it starts).
pub fn run(agent_dir: &Path) -> std::io::Result<Option<FirstRunOutcome>> {
    terminal::enable_raw_mode()?;
    let result = wizard(agent_dir);
    let _ = terminal::disable_raw_mode();
    // Restore the screen area we overwrote (the TUI's EnterAlternateScreen
    // also clears, but headless callers don't have one).
    let _ = std::io::stdout().write_all(b"\x1b[0J");
    result
}

fn wizard(agent_dir: &Path) -> std::io::Result<Option<FirstRunOutcome>> {
    let mut theme_idx = 0usize;
    // Step 1: theme.
    let theme = loop {
        paint_step1(theme_idx);
        match next_key()? {
            Key::Move(d) => theme_idx = move_idx(theme_idx, THEME_OPTIONS.len(), d),
            Key::Accept => break THEME_OPTIONS[theme_idx],
            Key::Cancel => return Ok(None),
        }
    };
    // Step 2: model.
    let mut model_idx = 0usize;
    let choice = loop {
        paint_step2(model_idx);
        match next_key()? {
            Key::Move(d) => model_idx = move_idx(model_idx, MODEL_OPTIONS.len(), d),
            Key::Accept => break model_idx,
            Key::Cancel => return Ok(None),
        }
    };
    if choice == 2 {
        return Ok(None); // "Skip for now"
    }
    let fake_chosen = choice == 1;
    if !fake_chosen {
        // The provider hint screen — Enter/Esc finish (the theme is kept).
        paint_hint();
        match next_key()? {
            Key::Accept | Key::Cancel => {}
            Key::Move(_) => unreachable!("no movement keys on the hint screen"),
        }
    }
    // Persist: the new settings.json ends the fresh gate (upstream: the
    // missing settings.json IS the "setup not completed" marker).
    write_settings(agent_dir, theme, fake_chosen)?;
    Ok(Some(FirstRunOutcome {
        theme: theme.to_string(),
        fake_chosen,
    }))
}

/// `<agent_dir>/settings.json` — written fresh (the gate guarantees the
/// file is absent). `firstRunFakeChosen` is the status-bar marker
/// (`fake/fake (test model)`); the config loader ignores unknown keys.
fn write_settings(agent_dir: &Path, theme: &str, fake_chosen: bool) -> std::io::Result<()> {
    let theme = if theme == "Light" { "light" } else { "dark" };
    let mut obj = serde_json::Map::new();
    obj.insert("theme".into(), serde_json::json!(theme));
    if fake_chosen {
        obj.insert("firstRunFakeChosen".into(), serde_json::json!(true));
    }
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::to_string_pretty(&serde_json::Value::Object(obj)).unwrap() + "\n",
    )
}

enum Key {
    Move(i8),
    Accept,
    Cancel,
}

fn move_idx(cur: usize, len: usize, delta: i8) -> usize {
    let next = cur as i32 + delta as i32;
    if next < 0 {
        0
    } else if next >= len as i32 {
        len - 1
    } else {
        next as usize
    }
}

fn next_key() -> std::io::Result<Key> {
    loop {
        event::poll(std::time::Duration::from_millis(50))?;
        match event::read()? {
            TermEvent::Key(k) => {
                let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                return Ok(match k.code {
                    KeyCode::Up | KeyCode::Char('k') if !ctrl => Key::Move(-1),
                    KeyCode::Down | KeyCode::Char('j') if !ctrl => Key::Move(1),
                    KeyCode::Enter if !ctrl => Key::Accept,
                    KeyCode::Esc | KeyCode::Char('c') if ctrl => Key::Cancel,
                    _ => continue,
                });
            }
            _ => {}
        }
    }
}

/// Clear from the cursor to the end and paint `lines` from the top.
fn paint(lines: &[String]) {
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[H\x1b[J");
    for l in lines {
        let _ = writeln!(out, "{l}");
    }
    let _ = out.flush();
}

fn option_lines(title_lines: &[&str], options: &[&str], cursor: usize) -> Vec<String> {
    let mut lines: Vec<String> = title_lines.iter().map(|s| s.to_string()).collect();
    lines.push(String::new());
    for (i, opt) in options.iter().enumerate() {
        let marker = if i == cursor { "▸ " } else { "  " };
        lines.push(format!("{marker}{opt}"));
    }
    lines.push(String::new());
    lines.push("↑↓ choose · enter ok · esc skip".into());
    lines
}

fn paint_step1(cursor: usize) {
    paint(&option_lines(
        &[
            "Welcome to pi-rust, the minimal coding agent.",
            "",
            "This is a fresh install — no model is configured yet.",
            "",
            "Pick a theme.",
        ],
        &THEME_OPTIONS,
        cursor,
    ));
}

fn paint_step2(cursor: usize) {
    paint(&option_lines(
        &[
            "This is a fresh install — no model is configured yet.",
            "",
            "What do you want to use?",
        ],
        &MODEL_OPTIONS,
        cursor,
    ));
}

fn paint_hint() {
    paint(&[
        "Set up a real provider:".into(),
        String::new(),
        "  pi-rust auth login <provider>".into(),
        String::new(),
        "Common providers: anthropic, openai, google, openrouter, groq,".into(),
        "mistral, xai, amazon-bedrock, github-copilot (see: pi-rust --list-models)".into(),
        "Tip: `--no-browser` prints the login URL for headless hosts.".into(),
        String::new(),
        "After logging in, restart pi-rust.".into(),
        String::new(),
        "enter finish".into(),
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("pi-rust-first-run-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn fresh_gate_requires_both_files_missing_and_default_dir() {
        let d = tmp("gate");
        assert!(
            is_fresh_default_install(&d, true),
            "empty default dir is fresh"
        );
        assert!(
            !is_fresh_default_install(&d, false),
            "a custom agent dir never prompts"
        );
        std::fs::write(d.join("settings.json"), "{}").unwrap();
        assert!(
            !is_fresh_default_install(&d, true),
            "settings.json ends freshness"
        );
        let _ = std::fs::remove_file(d.join("settings.json"));
        std::fs::write(d.join("auth.json"), "{}").unwrap();
        assert!(
            !is_fresh_default_install(&d, true),
            "auth.json ends freshness (migrating user)"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn write_settings_theme_and_fake_marker() {
        let d = tmp("write");
        write_settings(&d, "Dark", false).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(v["theme"], "dark");
        assert!(v.get("firstRunFakeChosen").is_none());
        // The config loader accepts the file (unknown keys ignored).
        let cfg = crate::config::load(&d).unwrap();
        assert_eq!(cfg.theme.as_deref(), Some("dark"));
        // The fake marker.
        write_settings(&d, "Light", true).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(v["theme"], "light");
        assert_eq!(v["firstRunFakeChosen"], true);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn move_idx_clamps() {
        assert_eq!(move_idx(0, 3, -1), 0);
        assert_eq!(move_idx(2, 3, 1), 2);
        assert_eq!(move_idx(0, 3, 1), 1);
        assert_eq!(move_idx(1, 3, -1), 0);
    }
}
