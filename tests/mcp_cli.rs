//! E5S9 v0 slice e2e (WP6): the `pi mcp` CLI — `add`/`remove`/`list` manage
//! the agent-dir mcp.json (upstream extensions/mcp/cli.ts + docs/mcp.md),
//! and `login`/`logout` are the typed E3S6 rejections (D17, PO 2026-11-24).
//!
//! Every run spawns the real binary with `PI_CODING_AGENT_DIR` pointed at a
//! fresh temp dir (the subcommand short-circuits before provider resolution —
//! no model, no sidecar, no session).

use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pi-rust-e5s9cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// One `pi mcp <args>` run against the agent dir.
fn mcp(agent_dir: &std::path::Path, args: &[&str]) -> Run {
    let out = Command::new(env!("CARGO_BIN_EXE_pi-rust"))
        .args(["mcp"])
        .args(args)
        .env("PI_CODING_AGENT_DIR", agent_dir)
        .output()
        .expect("running pi-rust mcp");
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn read_mcp_json(agent_dir: &std::path::Path) -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(agent_dir.join("mcp.json"))
            .unwrap_or_else(|e| panic!("mcp.json missing: {e}")),
    )
    .unwrap()
}

/// E5S9 acceptance 2: `add` + `list` + `remove` round-trip the agent-dir
/// mcp.json — the entry lands (command + args), `list` connects to it and
/// reports the live state (connected, tools, resources), `remove` takes the
/// entry out and leaves the others + the unrelated top-level keys alone.
#[test]
fn e5s9_mcp_add_list_remove_round_trip() {
    let dir = tmp_dir("roundtrip");
    let agent = dir.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    // An existing file with another entry + an unrelated top-level key.
    std::fs::write(
        agent.join("mcp.json"),
        r#"{"mcpServers":{"other":{"command":"node","args":["o.mjs"]}},"autoEnableCodemode":false}"#,
    )
    .unwrap();
    let fixture = repo().join("tests/fixtures/mcp-server-fixture.mjs");

    // add (stdio): command + args after `--`.
    let run = mcp(
        &agent,
        &["add", "fixture", "--", "node", fixture.to_str().unwrap()],
    );
    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("Added global MCP server \"fixture\""),
        "{}",
        run.stdout
    );
    let cfg = read_mcp_json(&agent);
    assert_eq!(cfg["mcpServers"]["fixture"]["command"], "node");
    assert_eq!(
        cfg["mcpServers"]["fixture"]["args"],
        json!([fixture.to_str().unwrap()])
    );
    // The existing entry + the unrelated key are untouched.
    assert_eq!(cfg["mcpServers"]["other"]["command"], "node");
    assert_eq!(cfg["autoEnableCodemode"], false);

    // list: connects to the fixture server and reports the live state — the
    // unconnectable `other` entry (a missing module) makes the run exit 1
    // (upstream: exit 1 when an enabled server is not connected).
    let run = mcp(&agent, &["list"]);
    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("fixture: connected, 2 tools"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("tools: echo, counter"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("offers resources"), "{}", run.stdout);
    assert!(run.stdout.contains("other: failed:"), "{}", run.stdout);

    // add replaces by name (the url form drops the command fields).
    let run = mcp(
        &agent,
        &[
            "add",
            "fixture",
            "--url",
            "http://127.0.0.1:9/m",
            "--exposure",
            "direct",
        ],
    );
    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout
            .contains("Replaced global MCP server \"fixture\""),
        "{}",
        run.stdout
    );
    let cfg = read_mcp_json(&agent);
    assert_eq!(cfg["mcpServers"]["fixture"]["url"], "http://127.0.0.1:9/m");
    assert!(cfg["mcpServers"]["fixture"].get("command").is_none());
    assert_eq!(cfg["mcpServers"]["fixture"]["exposure"], "direct");

    // remove: the entry goes, the other stays.
    let run = mcp(&agent, &["remove", "fixture"]);
    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("Removed global MCP server \"fixture\""),
        "{}",
        run.stdout
    );
    let cfg = read_mcp_json(&agent);
    assert!(cfg["mcpServers"].get("fixture").is_none());
    assert_eq!(cfg["mcpServers"]["other"]["command"], "node");
    let _ = std::fs::remove_dir_all(&dir);
}

/// E5S9 acceptance 2 (error side): unknown name → typed error naming the
/// configured servers (exit 1, file untouched); the add validation errors
/// (neither command nor url, bad name, bad exposure, unknown option) are
/// typed errors that write nothing.
#[test]
fn e5s9_mcp_typed_errors() {
    let dir = tmp_dir("errors");
    let agent = dir.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("mcp.json"),
        r#"{"mcpServers":{"docs":{"url":"http://127.0.0.1:1/m"}}}"#,
    )
    .unwrap();

    // remove: unknown name → exit 1, the error names the configured ones.
    let run = mcp(&agent, &["remove", "nope"]);
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr.contains("No global MCP server named \"nope\""),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("docs"), "{}", run.stderr);
    // The file is untouched by the failed remove.
    let cfg = read_mcp_json(&agent);
    assert!(cfg["mcpServers"]["docs"].is_object());

    // add: neither command nor url → usage error.
    assert_eq!(mcp(&agent, &["add", "x"]).code, Some(1));
    // add: both command and url → usage error.
    assert_eq!(
        mcp(
            &agent,
            &["add", "x", "--url", "http://127.0.0.1:1/m", "--", "cmd"]
        )
        .code,
        Some(1)
    );
    // add: bad name charset.
    assert_eq!(
        mcp(
            &agent,
            &["add", "bad name", "--url", "http://127.0.0.1:1/m"]
        )
        .code,
        Some(1)
    );
    // add: bad exposure.
    assert_eq!(
        mcp(
            &agent,
            &[
                "add",
                "x",
                "--url",
                "http://127.0.0.1:1/m",
                "--exposure",
                "loud"
            ]
        )
        .code,
        Some(1)
    );
    // add: unknown option.
    assert_eq!(
        mcp(
            &agent,
            &["add", "x", "--bogus", "1", "--url", "http://127.0.0.1:1/m"]
        )
        .code,
        Some(1)
    );
    // Nothing was written by the failed adds.
    let cfg = read_mcp_json(&agent);
    assert_eq!(cfg["mcpServers"].as_object().unwrap().len(), 1);

    // list: an invalid entry is a config error (exit 1, the message named).
    std::fs::write(
        agent.join("mcp.json"),
        r#"{"mcpServers":{"bad":{"type":"stdio"}}}"#,
    )
    .unwrap();
    let run = mcp(&agent, &["list"]);
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr.contains("config error"),
        "{}{}",
        run.stdout,
        run.stderr
    );

    // No config at all: the upstream "nothing configured" line, exit 0.
    let empty = dir.join("empty-agent");
    std::fs::create_dir_all(&empty).unwrap();
    let run = mcp(&empty, &["list"]);
    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("No MCP servers configured."),
        "{}",
        run.stdout
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// E5S9 acceptance 6: `pi mcp login/logout` are the typed rejections naming
/// the E3S6 backlog (D17, PO 2026-11-24) — exit 1, no OAuth implementation.
#[test]
fn e5s9_mcp_login_logout_typed_rejection() {
    let dir = tmp_dir("oauth");
    let agent = dir.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    for command in ["login", "logout"] {
        let run = mcp(&agent, &[command, "docs"]);
        assert_eq!(run.code, Some(1), "{command} exits 1");
        assert!(
            run.stderr.contains("E3S6"),
            "{command} names the backlog: {}",
            run.stderr
        );
        assert!(
            run.stderr.contains("not implemented"),
            "{command} says so plainly: {}",
            run.stderr
        );
    }
    // Missing server name → usage error, still exit 1.
    assert_eq!(mcp(&agent, &["login"]).code, Some(1));
    // The mcp.json is untouched by the rejections.
    assert!(!agent.join("mcp.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Help + unknown command (upstream `runMcpCommand` dispatch shape).
#[test]
fn e5s9_mcp_help_and_unknown_command() {
    let dir = tmp_dir("help");
    let agent = dir.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let run = mcp(&agent, &[]);
    assert_eq!(run.code, Some(0));
    assert!(run.stdout.contains("pi mcp add <server>"), "{}", run.stdout);
    assert!(run.stdout.contains("pi mcp list"), "{}", run.stdout);
    let run = mcp(&agent, &["--help"]);
    assert_eq!(run.code, Some(0));
    let run = mcp(&agent, &["bogus"]);
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr.contains("Unknown mcp command \"bogus\""),
        "{}",
        run.stderr
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Bug round 1 (WP6), bug 3 — the mcp.json race: 20 concurrent `pi mcp add`
/// runs used to lose entries (the read-modify-write had no locking — 5 of
/// 20 silently lost; a crash mid-write corrupted the file). The lock file +
/// atomic temp-then-rename write must keep all 20. A corrupt file stays a
/// typed error, and the lock is released even on that failure path (the
/// next add works).
#[test]
fn e5s9_mcp_add_concurrent_no_lost_entries() {
    let dir = tmp_dir("concurrent");
    let agent = dir.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::thread::scope(|s| {
        let agent = &agent;
        let handles: Vec<_> = (0..20)
            .map(|i| {
                s.spawn(move || {
                    let name = format!("server{i:02}");
                    let args = ["add", name.as_str(), "--url", "http://127.0.0.1:9/m"];
                    mcp(agent, &args)
                })
            })
            .collect();
        for (i, h) in handles.into_iter().enumerate() {
            let run = h.join().expect("thread panicked");
            assert_eq!(run.code, Some(0), "add #{i} failed\n{}", run.stderr);
        }
    });
    let cfg = read_mcp_json(&agent);
    let servers = cfg["mcpServers"].as_object().expect("mcpServers object");
    assert_eq!(servers.len(), 20, "lost entries: {servers:?}");
    for i in 0..20 {
        assert!(
            servers.contains_key(&format!("server{i:02}")),
            "server{i:02} missing: {servers:?}"
        );
    }
    // No lock/tmp leftovers after the runs.
    assert!(!agent.join("mcp.json.lock").exists(), "stale lock file");
    assert!(!agent.join("mcp.json.tmp").exists(), "stale tmp file");

    // Corrupt file: still a typed error (exit 1) for add AND remove, the
    // file is untouched, and the lock is released even on that failure
    // path — a valid config afterwards adds fine (no stale lock).
    std::fs::write(agent.join("mcp.json"), "not json {{{").unwrap();
    let run = mcp(&agent, &["add", "x", "--url", "http://127.0.0.1:9/m"]);
    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("Could not update"), "{}", run.stderr);
    let run = mcp(&agent, &["remove", "x"]);
    assert_eq!(run.code, Some(1), "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("Could not update"), "{}", run.stderr);
    assert_eq!(
        std::fs::read_to_string(agent.join("mcp.json")).unwrap(),
        "not json {{{",
        "the failed edits must not touch the corrupt file"
    );
    assert!(!agent.join("mcp.json.lock").exists(), "lock not released");
    std::fs::write(agent.join("mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
    let run = mcp(&agent, &["add", "x", "--url", "http://127.0.0.1:9/m"]);
    assert_eq!(run.code, Some(0), "{}{}", run.stdout, run.stderr);
    let _ = std::fs::remove_dir_all(&dir);
}
