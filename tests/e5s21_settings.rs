//! E5S21 (usability audit 2026-12-03 §P2-4 + §P2-7): the settings fields
//! users already set in pi actually work — `sessionDir` (session files
//! land under it), unknown keys (a one-time stderr diagnostic naming the
//! key, not a silent ignore), `shellPath` (the bash tool's shell), and the
//! `PI_*` env contract (process markers `PI_CODING_AGENT`/`AI_AGENT` +
//! the per-session `PI_SESSION_ID/FILE/PROVIDER/MODEL/REASONING_LEVEL`).

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pi-rust")
}

fn home(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("pi-rust-e5s21-home-{tag}-{}", std::process::id()));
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

/// A settings `sessionDir` holds the session file directly (the upstream
/// flat layout), and `--list-sessions` finds it there.
#[test]
fn session_dir_is_consumed() {
    let home = home("sessiondir");
    let agent = home.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let custom = home.join("custom-sessions");
    // serde_json builds the file: a raw `format!` would leave Windows
    // path backslashes unescaped (invalid JSON escape on CI).
    std::fs::write(
        agent.join("settings.json"),
        serde_json::json!({ "sessionDir": custom.display().to_string() }).to_string(),
    )
    .unwrap();
    let out = spawn(
        &home,
        &["--prompt", "hi", "--agent-dir", agent.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", combined(&out));
    let files: Vec<_> = std::fs::read_dir(&custom)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .collect();
    assert_eq!(files.len(), 1, "the session file must land in sessionDir");
    // And the default dir must NOT have been used.
    let default = agent.join("sessions");
    assert!(
        !default.exists()
            || std::fs::read_dir(&default)
                .map(|d| d.count() == 0)
                .unwrap_or(true),
        "no session file under the default dir"
    );
    // --list-sessions sees it in the custom dir. (The listing is JSON, so
    // on Windows the path arrives with escaped backslashes — compare the
    // JSON-escaped form; on Unix the replace is a no-op.)
    let out = spawn(
        &home,
        &["--list-sessions", "--agent-dir", agent.to_str().unwrap()],
    );
    let custom_json = custom.to_str().unwrap().replace('\\', "\\\\");
    assert!(combined(&out).contains(&custom_json), "{}", combined(&out));
    let _ = std::fs::remove_dir_all(&home);
}

/// Unknown top-level settings keys get a one-time stderr diagnostic naming
/// the key (still ignored — the run proceeds).
#[test]
fn unknown_settings_key_diagnosed() {
    let home = home("unknownkey");
    let agent = home.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("settings.json"),
        r#"{"theme":"dark","steeringMode":"one-at-a-time"}"#,
    )
    .unwrap();
    let out = spawn(
        &home,
        &["--prompt", "hi", "--agent-dir", agent.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", combined(&out));
    let c = combined(&out);
    assert!(
        c.contains("unknown key") && c.contains("steeringMode"),
        "the diagnostic must name the key:\n{c}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A settings `shellPath` is the shell the bash tool spawns, and the shell
/// child sees the `PI_*` contract (upstream bash.ts / setup.ts, pinned):
/// the process markers (`PI_CODING_AGENT=true`, `AI_AGENT=pi`) and the
/// per-session vars (fake model: `fake|fake`, the settings
/// `defaultThinkingLevel` as `PI_REASONING_LEVEL`). A scripted bash tool
/// call (scenario mode) drives it. Unix-only: the "shell" is a bash script
/// (a `+x` shebang script); on Windows the bash tool spawns Git Bash
/// itself, so there is no custom-shell e2e target (the `shellPath` wiring
/// is the same `bash_prog` selection the unit tests cover).
#[cfg(unix)]
#[test]
fn shell_path_and_pi_env_contract() {
    let home = home("shellpath");
    let agent = home.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // The "shell": a script that dumps the marker + session vars, then
    // forwards to a real bash for the command (the bash tool spawns
    // `<shell> -c <command>`).
    let shell = home.join("dumpshell.sh");
    std::fs::write(
        &shell,
        "#!/bin/bash\necho \"MARKERS:${PI_CODING_AGENT}/${AI_AGENT}\"\n\
         echo \"SESSION:${PI_SESSION_ID}|${PI_SESSION_FILE}|${PI_PROVIDER}|${PI_MODEL}|${PI_REASONING_LEVEL}\"\n\
         exec /bin/bash -c \"$1\"\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        agent.join("settings.json"),
        format!(
            "{{\"shellPath\":\"{}\",\"defaultThinkingLevel\":\"high\"}}",
            shell.display()
        ),
    )
    .unwrap();
    let scen = home.join("scenario.json");
    std::fs::write(
        &scen,
        serde_json::json!({"user_messages": ["run it"], "model_scripts": [[{"tool_call": {"name": "bash", "input": {"command": "true"}}}, {"text": "done"}]]})
            .to_string(),
    )
    .unwrap();
    let out = spawn(
        &home,
        &[
            "--scenario",
            scen.to_str().unwrap(),
            "--agent-dir",
            agent.to_str().unwrap(),
        ],
    );
    let c = combined(&out);
    assert!(out.status.success(), "{c}");
    assert!(
        c.contains("MARKERS:true/pi"),
        "the process markers must be set for the shell child:\n{c}"
    );
    // The fake model (provider/id "fake") + the settings level "high".
    assert!(
        c.contains("|fake|fake|high"),
        "the per-session PI_* vars must be injected:\n{c}"
    );
    let _ = std::fs::remove_dir_all(&home);
}
