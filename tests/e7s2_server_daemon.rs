//! E7S2 — the server daemon e2e: `pi-rust serve` in the background (a
//! test-managed child — foreground per D29, no PTY, cross-platform),
//! `pi-rust status` answers over the channel, the lock holds a second
//! `serve` out, a killed server's stale lock is cleaned up (the E7S1
//! path, POSIX), and the graceful shutdown (SIGTERM/SIGINT, POSIX)
//! releases it.
//!
//! The story's acceptance (docs/epics.md — Epic E7): "a rust-native
//! daemon (D25) ... takes the socket lock, holds the store, exposes
//! status/command over the channel ... e2e `serve` in background,
//! `status` answers". The daemon's unit tests (payload shape, client
//! formatting, the lock-error message, the graceful release) live in
//! `src/server_cli.rs` `mod tests`; the matrix is
//! `docs/tests/e7s2-server-daemon.md`.
//!
//! Windows notes (the E7S1 pattern): the pipe's name is kernel-owned and
//! freed at process exit — there is NO stale state to clean up, so the
//! stale-cleanup assertions are `#[cfg(unix)]` and the graceful signal
//! test runs on POSIX (SIGTERM/SIGINT); a Windows child is stopped by
//! killing it (the kernel frees the name — the next take succeeds).
//!
//! Determinism on loaded CI runners: the ready-wait polls `status` for up
//! to 30 s (the serve child's cold start is a process spawn + the channel
//! bind — milliseconds, but a loaded runner gets the full budget); every
//! assertion after "ready" is against a server that ANSWERED (its signal
//! handler is registered within microseconds of startup — long before any
//! SIGTERM the test can send, which follows a full status round-trip).

use pi_rust::server::{exchange, socket_path, Exchange, Request};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_pi-rust");

/// How long the ready-wait gives the serve child (a generous budget for
/// a loaded CI runner; the answer itself has its own 5 s deadline).
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// A SHORT temp dir on purpose (the E7S1 rule — the data dir +
/// `/server.sock` + the take's temporary name must fit the system's
/// socket-path limit; the symlink short path is E7S6's).
fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pi-e7s2-e2e-{}-{}",
        tag,
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A spawned `serve` child + its dirs: the guard kills + reaps the child
/// and removes the dirs on drop (no orphans across a panic either).
struct ServeChild {
    child: Child,
    data_dir: PathBuf,
    agent_dir: PathBuf,
    /// The child was reaped explicitly (`reap`/`kill_and_reap`) — the
    /// Drop guard then skips its own kill/wait (re-killing an already
    /// reaped pid races with pid reuse).
    exited: bool,
}

impl ServeChild {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Hard-kills the still-running child and reaps it (the explicit
    /// hard-kill path); marks it exited so the Drop guard does not
    /// re-kill/re-wait the pid.
    fn kill_and_reap(&mut self) {
        self.child.kill().expect("kill the serve child");
        self.reap();
    }

    /// Waits for the child to exit and marks it exited (the graceful
    /// path — the signal already ended it); returns the exit status.
    fn reap(&mut self) -> ExitStatus {
        let status = self.child.wait().expect("wait for the serve child");
        self.exited = true;
        status
    }

    /// Waits until `status` answers (the server is ready); returns the
    /// status payload (`--json`).
    fn wait_ready(&mut self) -> Value {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            let out = Command::new(BIN)
                .args(["status", "--data-dir"])
                .arg(&self.data_dir)
                .args(["--json"])
                .env_remove("PI_CODING_AGENT_DIR")
                .env_remove("PI_CODING_AGENT_SESSION_DIR")
                .output()
                .expect("spawn pi-rust status");
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                return serde_json::from_str(stdout.trim())
                    .unwrap_or_else(|e| panic!("the status answer is no JSON ({e}): {stdout}"));
            }
            // Fail fast with the child's own state when it died (a crash
            // at startup must not cost the full ready budget).
            match self.child.try_wait() {
                Ok(Some(status)) => panic!(
                    "the serve child died before becoming ready: {status} (data dir {})",
                    self.data_dir.display()
                ),
                Ok(None) => {}
                Err(e) => panic!("watching the serve child: {e}"),
            }
            assert!(
                Instant::now() < deadline,
                "the server did not answer `status` within {READY_TIMEOUT:?} (data dir {})",
                self.data_dir.display()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for ServeChild {
    fn drop(&mut self) {
        // A child the test already reaped is NOT re-killed/re-waited —
        // its pid may have been reused in the window (the pid-reuse
        // race); the dirs are still the guard's to remove.
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.data_dir);
        let _ = std::fs::remove_dir_all(&self.agent_dir);
    }
}

/// Spawns `pi-rust serve` in fresh dirs (`with_sessions` session files
/// pre-written into the agent dir's store).
fn spawn_serve(tag: &str, with_sessions: usize) -> ServeChild {
    spawn_serve_in(
        &temp_dir(tag),
        &temp_dir(&format!("{tag}-agent")),
        with_sessions,
    )
}

/// Spawns `pi-rust serve` in the GIVEN dirs (the stale-cleanup and the
/// graceful-release tests take over a killed/released server's dirs —
/// the lock's own file is what the next take must handle).
fn spawn_serve_in(data_dir: &Path, agent_dir: &Path, with_sessions: usize) -> ServeChild {
    // Session files through the store's on-disk shape (JSONL v3, D26b —
    // the header line `session_io.rs` documents; the count reads them on
    // demand through the existing listing). Written as DATA fixtures
    // (one JSON object per file), never as embedded code.
    let sessions = agent_dir.join("sessions");
    for i in 0..with_sessions {
        std::fs::create_dir_all(&sessions).unwrap();
        let header = json!({
            "type": "session",
            "version": 3,
            "id": format!("e7s2-session-{i}"),
            "timestamp": "2026-12-17T00:00:00.000Z",
            "cwd": std::env::temp_dir().to_string_lossy(),
        });
        std::fs::write(sessions.join(format!("s{i}.jsonl")), format!("{header}\n")).unwrap();
    }
    let child = Command::new(BIN)
        .args(["serve", "--data-dir"])
        .arg(data_dir)
        .args(["--agent-dir"])
        .arg(agent_dir)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pi-rust serve");
    ServeChild {
        child,
        data_dir: data_dir.to_path_buf(),
        agent_dir: agent_dir.to_path_buf(),
        exited: false,
    }
}

/// The acceptance e2e: `serve` in the background, `status` answers with
/// the payload field set, `ping` answers over the channel, the human
/// print carries the rows.
#[test]
fn e2e_serve_answers_ping_and_status() {
    let mut server = spawn_serve("e2e", 2);
    let payload = server.wait_ready();
    // The payload field set (the module-docs contract, D27).
    for key in [
        "version",
        "pid",
        "uptime_s",
        "data_dir",
        "agent_dir",
        "store_path",
        "store_roots",
        "session_count",
    ] {
        assert!(
            payload.get(key).is_some(),
            "the status payload lacks {key}: {payload}"
        );
    }
    assert_eq!(payload["version"], json!(env!("CARGO_PKG_VERSION")));
    assert_eq!(payload["pid"], json!(server.pid()));
    assert_eq!(
        Path::new(payload["data_dir"].as_str().unwrap()),
        server.data_dir
    );
    assert_eq!(
        Path::new(payload["agent_dir"].as_str().unwrap()),
        server.agent_dir
    );
    assert_eq!(
        Path::new(payload["store_path"].as_str().unwrap()),
        server.agent_dir.join("sessions")
    );
    assert_eq!(payload["session_count"], json!(2));
    assert!(payload["uptime_s"].as_f64().unwrap() >= 0.0);
    // `ping` over the real channel (the liveness echo, D27) — the e2e
    // drives the library client directly (the `status` subcommand only
    // asks `status`).
    match exchange(
        &socket_path(&server.data_dir),
        &Request::new("ping", json!({})),
        Duration::from_secs(10),
    )
    .unwrap()
    {
        Exchange::Answered(r) => {
            assert!(r.success, "the ping answers: {r:?}");
            assert_eq!(r.data, Some(json!({"pong": true, "pid": server.pid()})));
        }
        other => panic!("expected an answer, got {other:?}"),
    }
    // The human-readable print (the p4 shape: `running` + rows).
    let out = Command::new(BIN)
        .args(["status", "--data-dir"])
        .arg(&server.data_dir)
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .expect("spawn pi-rust status");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.starts_with("running\n"), "the p4 shape: {stdout}");
    assert!(stdout.contains(&server.pid().to_string()), "{stdout}");
    assert!(stdout.contains("sessions"), "{stdout}");
}

/// The lock: a second `serve` while the first runs refuses clearly
/// (exit 1, the "already runs" message) — and the first server keeps
/// answering.
#[test]
fn e2e_second_serve_fails_while_the_first_runs() {
    let mut server = spawn_serve("held", 0);
    server.wait_ready();
    let second = Command::new(BIN)
        .args(["serve", "--data-dir"])
        .arg(&server.data_dir)
        .args(["--agent-dir"])
        .arg(&server.agent_dir)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn the second pi-rust serve");
    assert!(
        !second.status.success(),
        "the second serve must fail (the lock holds)"
    );
    assert_eq!(
        second.status.code(),
        Some(1),
        "exit code per the repo convention (1 fatal)"
    );
    let stderr = String::from_utf8_lossy(&second.stderr).into_owned();
    assert!(
        stderr.contains("already runs"),
        "the refusal names it (the p4 shape): {stderr}"
    );
    // The first server still answers (the refusal did not disturb it).
    server.wait_ready();
}

/// The lock's stale side (POSIX): a KILLED server's socket file is stale
/// — the next `serve` cleans it up (the E7S1 threshold path) and takes
/// over. Windows: the kernel frees the pipe's name at process exit — no
/// stale state exists, the next take simply succeeds (asserted by the
/// shared tail).
#[test]
fn e2e_killed_server_lock_is_cleaned_up() {
    let mut server = spawn_serve("killed", 0);
    server.wait_ready();
    let path = socket_path(&server.data_dir);
    #[cfg(unix)]
    assert!(
        path.exists(),
        "the running server holds the socket file at {}",
        path.display()
    );
    // Kill (no handlers run — the hard-kill path; the helper marks the
    // child exited so the Drop guard does not re-kill the pid).
    server.kill_and_reap();
    #[cfg(unix)]
    assert!(
        path.exists(),
        "a killed holder's socket file stays stale (the next take cleans it)"
    );
    // The next serve takes over THE SAME dirs (POSIX: after the stale
    // wait-out cleans the killed holder's file; Windows: immediately —
    // the pipe's name was freed with the handle).
    let mut next = spawn_serve_in(&server.data_dir, &server.agent_dir, 0);
    let payload = next.wait_ready();
    assert!(payload["session_count"].is_number());
}

/// The graceful shutdown (POSIX): SIGTERM stops the serve loop and
/// RELEASES the lock — the socket file is gone when the child exits, and
/// the next `serve` takes over. (Windows has no SIGTERM; the graceful
/// release is unit-tested in `src/server_cli.rs` — the kernel frees the
/// pipe's name at process exit either way.)
#[cfg(unix)]
#[test]
fn e2e_sigterm_releases_the_lock() {
    let mut server = spawn_serve("sigterm", 0);
    server.wait_ready();
    let path = socket_path(&server.data_dir);
    assert!(path.exists());
    // SIGTERM to the child (the daemon traps it — the handler is
    // registered within microseconds of startup, long before this signal
    // can arrive after the full ready round-trip).
    let kill = Command::new("kill")
        .args(["-TERM", &server.pid().to_string()])
        .status()
        .expect("spawn kill -TERM");
    assert!(kill.success(), "kill -TERM reached the child");
    let status = server.reap();
    assert!(
        status.success(),
        "the graceful shutdown exits clean (got {status})"
    );
    assert!(
        !path.exists(),
        "the graceful shutdown released the lock (the socket file is gone)"
    );
    // And the lock is fully free: the next serve takes over the SAME dir.
    let mut next = spawn_serve_in(&server.data_dir, &server.agent_dir, 0);
    next.wait_ready();
}

/// The client's "not running" path: `status` against a data dir with no
/// server maps `NobodyHeld` to the clear error + exit 1.
#[test]
fn e2e_status_without_a_server_is_not_running() {
    let data_dir = temp_dir("nobody");
    std::fs::create_dir_all(&data_dir).unwrap();
    let out = Command::new(BIN)
        .args(["status", "--data-dir"])
        .arg(&data_dir)
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .expect("spawn pi-rust status");
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1), "exit 1 per the convention");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stderr.contains("server not running"),
        "the clear error names it: {stderr}"
    );
    std::fs::remove_dir_all(&data_dir).unwrap();
}
