//! E7S4 — the worker-per-session e2e: the server spawns one worker per
//! session (the hidden `__worker` mode, D31), the workers talk to it over
//! the E7S1 channel (D32), and THE CRASH BOUNDARY (D34 — the story's
//! crux, docs/epics.md): **two sessions = two workers; kill one; the
//! other keeps running; the server survives.** Plus idle-stop (D33),
//! heartbeat liveness past the stall window, the processLock wait
//! (p4 parity), the hidden mode's shape, the worker entry's typed
//! argument refusals, and the fix-round-1 resync regressions (W-25…
//! W-27): the REAL `__worker` under a CONTROLLED server (a test-owned
//! [`ServerChannel`] whose handler is the test's — the worker is a
//! CHILD OF THE TEST, so its exit code is the observable): a late
//! answer resyncs + still stops, a refused re-hello exits the stale
//! worker non-zero, a silent server trips the server-silence close.
//!
//! Cross-platform (the E7S3 `kill` lesson): the hard kill is
//! [`hard_kill_pid`] — POSIX runs the `kill` binary, Windows `taskkill
//! /F` (there is NO `kill.exe` on windows-latest); liveness/readiness
//! assertions ride the channel's `status` payload (no `ps`, no
//! `/proc`). No PTY; every child is Drop-guarded (the guard kills the
//! serve child AND the worker pids it recorded — a worker whose server
//! dies would self-stop via its own heartbeat/probe path, but the guard
//! does not rely on it).
//!
//! The macOS socket-path budget (the E7S1/E7S2 rule): every data dir
//! here can host the bound socket — `pi-e7s4-<tag>-<6hex>` is ≤ 22 bytes
//! for every tag below (temp ≤ 100, margin ≥ 3 against the 103-byte
//! limit); the agent dirs never bind. The timing knobs are the
//! `PI_RUST_WORKER_*_MS` env vars (the same env the workers read — one
//! setting drives both sides; `src/server/worker.rs` documents them).

use pi_rust::server::{exchange, socket_path, Exchange, Request, Response, ServerChannel, Take};
use serde_json::{json, Value};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_pi-rust");

/// How long a ready-wait gives a worker (a process spawn + the runtime
/// boot — generous on a loaded CI runner).
const WORKER_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a state-change wait gives (a crash cleanup, an idle stop —
/// the sweeper's cycle is 250 ms; the budgets are cycles of margin).
const STATE_TIMEOUT: Duration = Duration::from_secs(15);

/// A SHORT temp dir on purpose (the E7S1/E7S2 fix pattern): the data dir
/// hosts the bound socket (+ the take's 29-char temporary name); the
/// macOS budget is 103 bytes and the CI runner's TMPDIR measures 49 — so
/// the data dir must be ≤ 25 (≲22 with margin): `pi-e7s4-<tag>-<6hex>`
/// is ≤ 22 for every tag below. The 6 hex digits keep the dirs unique
/// per run; the E7S6 short link covers deep data dirs
/// (tests/e7s6_file_layout.rs) — this suite keeps the short shape; the
/// typed guard stays.
fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pi-e7s4-{}-{}",
        tag,
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A spawned `serve` child + its dirs + the worker pids it spawned: the
/// guard kills the child, the recorded worker pids (a worker orphaned by
/// a hard-killed server self-stops via its own probe path — the guard
/// does not rely on it) and removes the dirs (no orphans across a
/// panic either).
struct ServeChild {
    child: Child,
    data_dir: PathBuf,
    agent_dir: PathBuf,
    /// The child was reaped explicitly — the Drop guard skips its own
    /// kill/wait (the pid-reuse race).
    exited: bool,
    /// The worker pids to kill on drop (the tests record what they
    /// spawned; the guard's kills are best-effort — a worker that
    /// already exited reads as a failed kill, harmlessly).
    worker_pids: Mutex<Vec<u32>>,
    /// The child's stderr lines (the E7S2/E7S3 pattern): a reader thread
    /// feeds the vec as the lines arrive (the pipe never backs up — the
    /// child is never blocked writing stderr); the thread ends at the
    /// child's exit on its own (the vec is shared, nothing joins it).
    log: Arc<Mutex<Vec<String>>>,
}

impl ServeChild {
    /// Records a worker pid (the guard kills it on drop).
    fn note_worker(&self, pid: u32) {
        self.worker_pids.lock().unwrap().push(pid);
    }

    /// The captured stderr lines, joined (the child's own log).
    fn stderr_text(&self) -> String {
        self.log.lock().unwrap().join("\n")
    }

    /// Whether a stderr line contains `needle` (the lifecycle's corelog
    /// lines — serve's stderr is the worker lifecycle's trace).
    fn stderr_has(&self, needle: &str) -> bool {
        self.log.lock().unwrap().iter().any(|l| l.contains(needle))
    }

    /// Waits until a stderr line contains `needle` (the death panic
    /// joins the reader for the full text).
    fn wait_stderr_line(&self, needle: &str, bound: Duration) {
        let deadline = Instant::now() + bound;
        loop {
            if self.stderr_has(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no stderr line containing {needle:?} within {bound:?}\nstderr:\n{}",
                self.stderr_text()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The `status` payload over the channel (the E7S1 `exchange` — the
    /// test's client of the server).
    fn status(&self) -> Value {
        self.ask("status", json!({}))
    }

    /// One channel request (an error answer panics with the server's
    /// message — every call below asserts on the answer, never on a
    /// silent failure).
    fn ask(&self, command: &str, params: Value) -> Value {
        match exchange(
            &socket_path(&self.data_dir),
            &Request::new(command, params),
            Duration::from_secs(5),
        ) {
            Ok(Exchange::Answered(response)) => {
                assert!(
                    response.success,
                    "{command} failed: {}",
                    response.error.unwrap_or_else(|| "(no message)".into())
                );
                response.data.unwrap_or(Value::Null)
            }
            Ok(Exchange::NobodyHeld) => {
                panic!("the server is not answering on {}", self.data_dir.display())
            }
            Ok(Exchange::TimedOut) => panic!("{command} did not answer within the deadline"),
            Err(e) => panic!("{command} failed: {e:#}"),
        }
    }

    /// The `status` payload's `workers` array.
    fn workers(&self) -> Vec<Value> {
        self.status()["workers"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// The tracked worker of `session` (its payload row; `None` when the
    /// session has no live worker).
    fn worker_of(&self, session: &str) -> Option<Value> {
        self.workers()
            .into_iter()
            .find(|w| w["session"].as_str() == Some(session))
    }

    /// Waits until `session`'s worker is tracked AND running (the spawn
    /// answered; the worker booted, took its lock, said hello); returns
    /// its pid.
    fn wait_worker_running(&self, session: &str) -> u32 {
        let deadline = Instant::now() + WORKER_TIMEOUT;
        loop {
            if let Some(w) = self.worker_of(session) {
                if w["status"].as_str() == Some("running") {
                    return w["pid"].as_u64().expect("the pid") as u32;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the worker of {session} did not reach running within {WORKER_TIMEOUT:?}: {:?}",
                self.workers()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits until `session` has NO tracked worker (the crash cleanup /
    /// the idle stop removed the record).
    fn wait_worker_gone(&self, session: &str, bound: Duration) {
        let deadline = Instant::now() + bound;
        loop {
            if self.worker_of(session).is_none() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the worker of {session} is still tracked within {bound:?}: {}",
                self.worker_of(session).unwrap()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Spawns a worker for `session` (the admin command over the
    /// channel); returns the answer's data (`{session, pid, incarnation}`).
    fn spawn_worker(&self, session: &str) -> Value {
        let data = self.ask("worker.spawn", json!({"session": session}));
        let pid = data["pid"].as_u64().expect("the spawned pid") as u32;
        self.note_worker(pid);
        data
    }
}

impl Drop for ServeChild {
    fn drop(&mut self) {
        // The workers first (a hard-killed serve child orphans them —
        // they would self-stop via their probe path, but the guard does
        // not rely on it: the dirs go away with the test).
        for pid in self.worker_pids.lock().unwrap().iter() {
            hard_kill_pid(*pid);
        }
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.data_dir);
        let _ = std::fs::remove_dir_all(&self.agent_dir);
    }
}

/// Spawns `pi-rust serve` in fresh dirs with the worker-timing env the
/// test asks for (`env`: the `PI_RUST_WORKER_*_MS` overrides).
fn spawn_serve(tag: &str, env: &[(&str, &str)]) -> ServeChild {
    let data_dir = temp_dir(tag);
    let agent_dir = temp_dir(&format!("{tag}-ag"));
    let mut cmd = Command::new(BIN);
    cmd.args(["serve", "--data-dir"])
        .arg(&data_dir)
        .args(["--agent-dir"])
        .arg(&agent_dir)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn pi-rust serve");
    let pipe = child.stderr.take().expect("the spawn piped stderr");
    let log = Arc::new(Mutex::new(Vec::new()));
    let feed = Arc::clone(&log);
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(pipe).lines() {
            match line {
                Ok(l) => feed.lock().unwrap().push(l),
                Err(_) => break,
            }
        }
    });
    let mut server = ServeChild {
        child,
        data_dir,
        agent_dir,
        exited: false,
        worker_pids: Mutex::new(Vec::new()),
        log,
    };
    // The server is ready when `ping` answers (the channel is bound —
    // the take finished before the handler served).
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let answered = matches!(
            exchange(
                &socket_path(&server.data_dir),
                &Request::new("ping", json!({})),
                Duration::from_secs(2)
            ),
            Ok(Exchange::Answered(_))
        );
        if answered {
            break;
        }
        match server.child.try_wait() {
            Ok(Some(status)) => panic!("the serve child died before becoming ready: {status}"),
            Ok(None) => {}
            Err(e) => panic!("watching the serve child: {e}"),
        }
        assert!(
            Instant::now() < deadline,
            "the server did not answer `ping` within the budget"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    server
}

/// The default worker timings for the e2e (fast but unambiguous):
/// heartbeats every 300 ms, stall 30 s (the p4 number — the e2e's
/// windows are far inside it), idle 300 s (the p4 `IDLE_MS` — only the
/// idle test overrides it).
const FAST_TIMINGS: &[(&str, &str)] = &[
    ("PI_RUST_WORKER_HEARTBEAT_MS", "300"),
    ("PI_RUST_WORKER_STALL_MS", "30000"),
    ("PI_RUST_WORKER_IDLE_MS", "300000"),
];

/// `kill -<signal> <pid>` (the E7S2/E7S3 e2e's signal path — the `kill`
/// binary, POSIX runners; the DASHED form is the one every `kill`
/// dialect accepts).
fn kill_signal(signal: &str, pid: u32) -> bool {
    Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The hard kill by pid (the crash test's kill — cross-platform, the
/// E7S3 lesson: POSIX runs the `kill` binary; Windows `taskkill /PID <pid>
/// /F` — there is NO `kill.exe` on windows-latest, and an ungated `kill`
/// use fails the crash e2e deterministically there).
fn hard_kill_pid(pid: u32) -> bool {
    #[cfg(unix)]
    {
        kill_signal("KILL", pid)
    }
    #[cfg(not(unix))]
    {
        let pid = pid.to_string();
        Command::new("taskkill")
            .args(["/PID", pid.as_str(), "/F"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

// ── the e2e tests ────────────────────────────────────────────────────────

/// **W-01 — two sessions = two workers:** the server spawns one worker
/// process per session (distinct pids, distinct incarnations), both
/// reach `running` over the channel, the workers' session files count
/// in `status` (the store is the worker's), the server answers, and a
/// second spawn for a running session is refused (p4: one worker at a
/// time).
#[test]
fn e2e_two_sessions_two_workers() {
    let server = spawn_serve("two", FAST_TIMINGS);
    let a = server.spawn_worker("s1");
    let b = server.spawn_worker("s2");
    assert_ne!(a["pid"], b["pid"], "one worker PROCESS per session (D26a)");
    assert!(
        b["incarnation"].as_u64().unwrap() > a["incarnation"].as_u64().unwrap(),
        "the incarnations ascend: {a} {b}"
    );
    let pid_a = server.wait_worker_running("s1");
    let pid_b = server.wait_worker_running("s2");
    server.note_worker(pid_a);
    server.note_worker(pid_b);
    assert_eq!(server.worker_of("s1").unwrap()["pid"], json!(pid_a));
    assert_eq!(server.worker_of("s2").unwrap()["pid"], json!(pid_b));
    assert_eq!(server.status()["worker_count"], json!(2));
    // The workers' session files live in the store (the daemon counts
    // them on demand — the worker booted its runtime through
    // `session.rs`, D26b).
    assert!(
        server.status()["session_count"].as_u64().unwrap() >= 2,
        "the worker session files count: {}",
        server.status()
    );
    // A second spawn for a RUNNING session is refused (one worker per
    // session — the refusal names the live worker).
    let refused = exchange(
        &socket_path(&server.data_dir),
        &Request::new("worker.spawn", json!({"session": "s1"})),
        Duration::from_secs(5),
    )
    .unwrap();
    match refused {
        Exchange::Answered(response) => {
            assert!(
                !response.success,
                "a running session refuses a second worker"
            );
            let err = response.error.unwrap();
            assert!(err.contains("already runs"), "{err}");
        }
        other => panic!("the refusal answers, not {other:?}"),
    }
    // The server itself is healthy through it all.
    assert!(server.ask("ping", json!({}))["pong"] == json!(true));
}

/// **W-02 — THE CRASH BOUNDARY (D34, the story's crux):** two workers
/// run; worker A is HARD-KILLED; the server detects the death, cleans
/// up A's record (no trace but the corelog line), and **worker B keeps
/// running** (its heartbeats keep it alive past the stall window) while
/// **the server survives** (ping/status answer, the serve child lives).
/// A's session file survives the crash (the store is not corrupted).
#[test]
fn e2e_a_crashed_worker_is_cleaned_up_the_other_keeps_running() {
    // A short stall window (3 s): the cleanup must land inside the test
    // budget whether the sweeper's exit-detection or the stall path
    // finds the death (both are D34's detection; the unit tests pin the
    // stall branch itself).
    let mut server = spawn_serve(
        "crash",
        &[
            ("PI_RUST_WORKER_HEARTBEAT_MS", "300"),
            ("PI_RUST_WORKER_STALL_MS", "3000"),
            ("PI_RUST_WORKER_IDLE_MS", "300000"),
        ],
    );
    server.spawn_worker("wa");
    server.spawn_worker("wb");
    let pid_a = server.wait_worker_running("wa");
    let pid_b = server.wait_worker_running("wb");
    server.note_worker(pid_a);
    server.note_worker(pid_b);
    // The hard kill — cross-platform (the E7S3 lesson).
    assert!(hard_kill_pid(pid_a), "the test can hard-kill the worker");
    // The server cleans A up (D34): the record is gone...
    server.wait_worker_gone("wa", STATE_TIMEOUT);
    // ...with the crash line as the trace (serve's stderr).
    server.wait_stderr_line("crashed", STATE_TIMEOUT);
    assert!(
        server.stderr_has("the server keeps serving"),
        "the cleanup line names the survival: {}",
        server.stderr_text()
    );
    // ...B KEEPS RUNNING (past the 3 s stall window — its heartbeats
    // every 300 ms are the liveness the sweeper sees).
    std::thread::sleep(Duration::from_secs(5));
    let still = server.worker_of("wb").unwrap_or_else(|| {
        panic!(
            "worker B died with A — the crash boundary failed: {}",
            server.stderr_text()
        )
    });
    assert_eq!(still["pid"], json!(pid_b), "B is the SAME worker");
    assert_eq!(still["status"], json!("running"));
    assert_eq!(server.status()["worker_count"], json!(1));
    // THE SERVER SURVIVES: ping + status answer; the serve child lives.
    assert!(server.ask("ping", json!({}))["pong"] == json!(true));
    assert!(server.status()["pid"].as_u64().is_some());
    match server.child.try_wait() {
        Ok(None) => {}
        Ok(Some(status)) => {
            panic!("the server DIED with the worker ({status}) — the crash boundary failed")
        }
        Err(e) => panic!("watching the serve child: {e}"),
    }
    // A's session file survived the crash (the store is on disk, D26b —
    // a crash takes the worker, not the store).
    let session_file = server.agent_dir.join("sessions").join("wa.jsonl");
    assert!(
        session_file.exists(),
        "the crashed worker's session file survives: {}",
        session_file.display()
    );
}

/// **W-03 — the crashed session's worker respawns:** after W-02's
/// cleanup, `worker.spawn` for the SAME session starts a FRESH worker
/// (a new pid, a higher incarnation) that reaches `running` — proving
/// the record cleanup AND the processLock release (the kernel-held
/// flock/CreateFileW released the crashed worker's lock at its death —
/// a stale file lock would make the respawn wait out the lock and miss
/// the budget).
#[test]
fn e2e_the_crashed_sessions_worker_respawns() {
    let server = spawn_serve(
        "respawn",
        &[
            ("PI_RUST_WORKER_HEARTBEAT_MS", "300"),
            ("PI_RUST_WORKER_STALL_MS", "3000"),
            ("PI_RUST_WORKER_IDLE_MS", "300000"),
        ],
    );
    let first = server.spawn_worker("s1");
    let pid_a = server.wait_worker_running("s1");
    server.note_worker(pid_a);
    assert!(hard_kill_pid(pid_a));
    server.wait_worker_gone("s1", STATE_TIMEOUT);
    // The respawn: a new process, a new incarnation, running inside the
    // budget (the lock was released at the crash — the kernel holds it,
    // not the file).
    let second = server.spawn_worker("s1");
    let pid_b = server.wait_worker_running("s1");
    server.note_worker(pid_b);
    assert_ne!(pid_b, pid_a, "the respawn is a NEW process");
    assert!(
        second["incarnation"].as_u64().unwrap() > first["incarnation"].as_u64().unwrap(),
        "the respawn carries a HIGHER incarnation: {first} {second}"
    );
    // The server is healthy through the cycle.
    assert!(server.ask("ping", json!({}))["pong"] == json!(true));
}

/// **W-04 — idle-stop (D33):** a worker with no session activity is
/// stopped by the SERVER (the idle directive rides the heartbeat
/// answer; the worker closes bounded and says `worker.stop`); the
/// record is cleaned up, the server keeps serving, and the session can
/// be given a fresh worker afterwards.
#[test]
fn e2e_idle_workers_are_stopped_by_the_server() {
    // A short idle window (1.5 s) — the p4 default (5 min, `IDLE_MS`)
    // is the production value; the e2e proves the mechanism.
    let server = spawn_serve(
        "idle",
        &[
            ("PI_RUST_WORKER_HEARTBEAT_MS", "300"),
            ("PI_RUST_WORKER_STALL_MS", "30000"),
            ("PI_RUST_WORKER_IDLE_MS", "1500"),
        ],
    );
    server.spawn_worker("s1");
    let pid = server.wait_worker_running("s1");
    server.note_worker(pid);
    // The worker idles out: the sweeper arms the stop (or the
    // heartbeat itself arms it), the worker's bounded close runs, the
    // record is removed.
    server.wait_worker_gone("s1", STATE_TIMEOUT);
    server.wait_stderr_line("idle", STATE_TIMEOUT);
    // The server keeps serving + the session takes a fresh worker (the
    // idle stop is a stop, not a failure — the session is usable again).
    assert!(server.ask("ping", json!({}))["pong"] == json!(true));
    let again = server.spawn_worker("s1");
    assert!(again["pid"].as_u64().is_some());
    let pid2 = server.wait_worker_running("s1");
    server.note_worker(pid2);
    assert_ne!(pid2, pid, "the fresh worker is a new process");
}

/// **W-05 — heartbeat liveness (D33's other half):** a worker whose
/// heartbeats flow is NOT declared stalled even when the stall window
/// passes many times over (the stall detection is the heartbeat LOSS
/// detector — p4's 30 s worker-stall number).
#[test]
fn e2e_heartbeats_keep_a_worker_past_the_stall_window() {
    // Stall 2 s; heartbeats 300 ms — the worker survives 3+ stall
    // windows.
    let server = spawn_serve(
        "hb",
        &[
            ("PI_RUST_WORKER_HEARTBEAT_MS", "300"),
            ("PI_RUST_WORKER_STALL_MS", "2000"),
            ("PI_RUST_WORKER_IDLE_MS", "300000"),
        ],
    );
    server.spawn_worker("s1");
    let pid = server.wait_worker_running("s1");
    server.note_worker(pid);
    std::thread::sleep(Duration::from_secs(6)); // 3× the stall window
    let w = server.worker_of("s1").unwrap_or_else(|| {
        panic!(
            "the heartbeating worker was declared stalled: {}",
            server.stderr_text()
        )
    });
    assert_eq!(w["pid"], json!(pid), "the SAME worker survived");
    assert_eq!(w["status"], json!("running"));
    assert!(server.ask("ping", json!({}))["pong"] == json!(true));
}

/// **W-06 — the hidden mode (D31):** `__worker` is NOT in the main
/// `--help` (internal — the user-facing control CLI is E7S5), while the
/// mode's own help describes it.
#[test]
fn e2e_the_worker_mode_is_hidden_from_help() {
    let out = Command::new(BIN)
        .arg("--help")
        .output()
        .expect("spawn pi-rust --help");
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        !help.contains("__worker"),
        "the worker mode is internal — not in --help"
    );
    let own = Command::new(BIN)
        .args(["__worker", "--help"])
        .output()
        .expect("spawn pi-rust __worker --help");
    assert!(own.status.success());
    let own_text = String::from_utf8_lossy(&own.stdout).into_owned();
    assert!(
        own_text.contains("__worker"),
        "the mode's own help names it"
    );
    assert!(
        own_text.contains("not user-facing"),
        "the mode says so: {own_text}"
    );
}

/// **W-07 — the worker entry's typed refusals:** the required flags +
/// the session-id trust boundary (a path segment, never `.`/`..` — the
/// lock file's name) fail with exit 1 and a naming message.
#[test]
fn e2e_the_worker_entry_rejects_bad_arguments() {
    let no_args = Command::new(BIN)
        .arg("__worker")
        .output()
        .expect("spawn pi-rust __worker");
    assert!(!no_args.status.success(), "the missing flag is fatal");
    let err = String::from_utf8_lossy(&no_args.stderr).into_owned();
    assert!(
        err.contains("--session"),
        "the refusal names the flag: {err}"
    );
    let bad_id = Command::new(BIN)
        .args(["__worker", "--session", "../escape"])
        .arg("--data-dir")
        .arg(temp_dir("badid"))
        .output()
        .expect("spawn pi-rust __worker");
    assert!(!bad_id.status.success());
    let err = String::from_utf8_lossy(&bad_id.stderr).into_owned();
    assert!(
        err.contains("no valid session id"),
        "the trust boundary refuses: {err}"
    );
}

/// **W-08 — the processLock (p4 parity):** a second worker of a session
/// whose first worker still RUNS waits out the lock and fails naming
/// it ("the session's previous worker still holds the session's lock —
/// it has not exited"), while the first worker is untouched. The lock
/// is kernel-held (flock/CreateFileW — released at ANY exit), so the
/// failed second worker never touches the store or the channel. The
/// first worker is the SERVER-spawned one (the realistic flow — the
/// server's spawn is what gives it its record; a worker appearing
/// without one is refused at the hello, the stale-worker rule); the
/// second is the manual duplicate (it fails at the lock — before any
/// hello — so the registry never sees it).
#[test]
fn e2e_a_second_worker_waits_out_the_process_lock() {
    let server = spawn_serve("lock", FAST_TIMINGS);
    // The first worker: spawned by the server (its record + the lock +
    // the session file are the server's spawn's work); it lives (the
    // idle default is 300 s — far outside the test).
    server.spawn_worker("dup");
    let pid_first = server.wait_worker_running("dup");
    server.note_worker(pid_first);
    // The second worker (same session, a short lock wait): it must fail
    // naming the lock — the first worker holds it. (A hello refusal —
    // the stale-worker rule — would name something else; the assertion
    // below pins the LOCK path.)
    let data_dir = server.data_dir.clone();
    let agent_dir = server.agent_dir.clone();
    let second = Command::new(BIN)
        .args(["__worker", "--session", "dup"])
        .args(["--data-dir"])
        .arg(&data_dir)
        .args(["--agent-dir"])
        .arg(&agent_dir)
        .args(["--lock-wait", "2"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the second worker");
    let output = second.wait_with_output().expect("the second worker exits");
    assert!(!output.status.success(), "the second worker fails");
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        err.contains("previous worker"),
        "the refusal names the held lock (p4's shape): {err}"
    );
    // The first worker is UNTOUCHED by the failed second attempt.
    assert!(
        server.worker_of("dup").is_some(),
        "the first worker keeps its session: {}",
        server.stderr_text()
    );
    assert!(server.ask("ping", json!({}))["pong"] == json!(true));
    // The guard kills the first worker (its lock releases at its exit —
    // the kernel holds it, not the file); nothing is waited for here.
}

// ── the controlled control-server harness (fix-round-1 #1/#2/#3) ────────
//
// The fix-round-1 regressions drive the REAL `__worker` binary against a
// CONTROLLED server: a test-owned [`ServerChannel`] (the E7S1 channel IS
// the server's — no second implementation) whose handler is the test's.
// The worker is a CHILD OF THE TEST, so its exit code + drained stderr
// are the observables (the pre-fix wedge is exactly "the worker never
// exits").

/// The controlled server's shared state (the regressions' knobs): the
/// hello/heartbeat counters, the first-heartbeat delay (the desync
/// trigger), the re-hello refusal (the restart shape), the stop arming
/// and the total silence (the stalled-server shape).
#[derive(Debug)]
struct Control {
    hellos: AtomicU64,
    heartbeats: AtomicU64,
    /// The FIRST heartbeat's answer is delayed past the worker's
    /// deadline (the desync trigger — fix-round-1 #1: the stale answer
    /// lands after the worker gave up on it; pre-fix it sits in the
    /// client's persistent buffer and fails every later id check).
    delay_first: bool,
    /// Every hello after the first is REFUSED (the restart shape —
    /// fix-round-1 #2: the server has no record of the worker).
    refuse_rehello: bool,
    /// Arm the stop directive at this heartbeat count (0 = never).
    stop_after: u64,
    /// The server lives but answers NOTHING past the first hello (the
    /// stalled-server shape — fix-round-1 #3: the probe's ping lands as
    /// `TimedOut` = "alive"; the worker's server-silence close must
    /// trip).
    silent: bool,
}

impl Control {
    fn new(delay_first: bool, refuse_rehello: bool, stop_after: u64, silent: bool) -> Control {
        Control {
            hellos: AtomicU64::new(0),
            heartbeats: AtomicU64::new(0),
            delay_first,
            refuse_rehello,
            stop_after,
            silent,
        }
    }
}

/// Spawns the controlled server in `dir` and returns its handle (kept
/// alive for the test's duration — the socket must stay bound;
/// [`ServerChannel::stop`] ends the accept loop). The handler answers on
/// a thread per connection (the E7S1 channel's own shape) — the
/// worker's reconnects are new connections and get new handlers.
fn spawn_control_server(dir: &Path, control: Control) -> Arc<ServerChannel> {
    let Take::Taken(channel) =
        ServerChannel::take(dir).expect("the controlled server takes the channel dir")
    else {
        panic!("the controlled server takes the channel");
    };
    let channel = Arc::new(channel);
    let state = Arc::new(control);
    let serve_channel = Arc::clone(&channel);
    std::thread::spawn(move || {
        let _ = serve_channel.serve(move |req: Request| -> Response {
            match req.command.as_str() {
                "ping" => {
                    if state.silent {
                        // The stalled server: the answer never lands —
                        // the worker's probe reads `TimedOut` ("alive" —
                        // p4's "a server that lives but stalls").
                        std::thread::sleep(Duration::from_secs(60));
                    }
                    Response::ok(req.id, "ping", Some(json!({"pong": true})))
                }
                "worker.hello" => {
                    let n = state.hellos.fetch_add(1, Ordering::SeqCst) + 1;
                    if state.silent && n > 1 {
                        std::thread::sleep(Duration::from_secs(60));
                    }
                    if state.refuse_rehello && n > 1 {
                        Response::err(
                            req.id,
                            "worker.hello",
                            format!(
                                "no worker was spawned for session s1 (the test server restarted) — hello #{n} refused"
                            ),
                        )
                    } else {
                        Response::ok(req.id, "worker.hello", Some(json!({"incarnation": 1})))
                    }
                }
                "worker.heartbeat" => {
                    let n = state.heartbeats.fetch_add(1, Ordering::SeqCst) + 1;
                    if state.delay_first && n == 1 {
                        // The late answer (fix-round-1 #1's trigger): the
                        // worker's deadline (one heartbeat interval) passes
                        // before this lands.
                        std::thread::sleep(Duration::from_millis(800));
                    }
                    if state.silent {
                        std::thread::sleep(Duration::from_secs(60));
                    }
                    if state.stop_after > 0 && n >= state.stop_after {
                        Response::ok(
                            req.id,
                            "worker.heartbeat",
                            Some(json!({"stop": true, "reason": "the test server asked this worker to stop"})),
                        )
                    } else {
                        Response::ok(req.id, "worker.heartbeat", Some(json!({"stop": false})))
                    }
                }
                "worker.event" | "worker.stop" | "worker.crash" => {
                    Response::ok(req.id, req.command.clone(), Some(json!({"ok": true})))
                }
                other => Response::err(req.id, other, format!("unknown command {other}")),
            }
        });
    });
    channel
}

/// The REAL `__worker` process under test (a child of the test — its
/// exit code is THE observable of the fix-round-1 regressions) + its
/// drained stderr (the worker's corelog lines — the diagnostics).
struct WorkerProc {
    child: Child,
    data_dir: PathBuf,
    agent_dir: PathBuf,
    log: Arc<Mutex<Vec<String>>>,
}

impl WorkerProc {
    fn text(&self) -> String {
        self.log.lock().unwrap().join("\n")
    }

    /// Whether the drained stderr contains `needle` (polled briefly —
    /// the reader thread may lag the child's exit by a hair).
    fn text_has(&self, needle: &str) -> bool {
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            if self.log.lock().unwrap().iter().any(|l| l.contains(needle)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits (bounded) for the worker to exit; returns its exit code
    /// (`None` = a signal). A worker that does not exit within the bound
    /// FAILS the test with its stderr — the pre-fix wedge (fix-round-1
    /// #1/#2/#3) is exactly "the worker never exits".
    fn wait_exit(&mut self, bound: Duration) -> Option<i32> {
        let deadline = Instant::now() + bound;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) => {}
                Err(e) => panic!("watching the worker: {e}"),
            }
            assert!(
                Instant::now() < deadline,
                "the worker did not exit within {bound:?}\nstderr:\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for WorkerProc {
    fn drop(&mut self) {
        // The worker is a test child: the guard kills it if it wedged
        // (the test does not rely on the worker's own exit paths — the
        // pre-fix wedge would otherwise outlive the test) and removes
        // its dirs.
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.data_dir);
        let _ = std::fs::remove_dir_all(&self.agent_dir);
    }
}

/// Spawns the REAL `__worker` binary against the controlled server in
/// `data_dir` (piped + drained stderr; `env`: the worker-timing knobs).
fn spawn_worker_under(
    data_dir: &Path,
    agent_dir: &Path,
    session: &str,
    env: &[(&str, &str)],
) -> WorkerProc {
    let mut cmd = Command::new(BIN);
    cmd.args(["__worker", "--session", session])
        .args(["--data-dir"])
        .arg(data_dir)
        .args(["--agent-dir"])
        .arg(agent_dir)
        .args(["--lock-wait", "5"])
        .env_remove("PI_CODING_AGENT_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn the worker under test");
    let pipe = child.stderr.take().expect("the spawn piped stderr");
    let log = Arc::new(Mutex::new(Vec::new()));
    let feed = Arc::clone(&log);
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(pipe).lines() {
            match line {
                Ok(l) => feed.lock().unwrap().push(l),
                Err(_) => break,
            }
        }
    });
    WorkerProc {
        child,
        data_dir: data_dir.to_path_buf(),
        agent_dir: agent_dir.to_path_buf(),
        log,
    }
}

/// **W-25 — a late answer resyncs the worker; it still stops
/// (fix-round-1 #1):** the first heartbeat's answer is DELAYED past the
/// worker's deadline (the desync's trigger: the stale answer would sit
/// in the client's persistent buffer and fail EVERY later id check —
/// pre-fix the channel ran one answer behind forever and the stop
/// directive was eaten by the id-mismatch error). The worker must drop
/// the channel, reconnect, re-`worker.hello` — and carry on: it still
/// receives the stop directive and closes clean (exit 0).
#[test]
fn e2e_a_late_answer_resyncs_the_worker_and_it_still_stops() {
    let data_dir = temp_dir("resync");
    let agent_dir = temp_dir("resync-ag");
    let server = spawn_control_server(
        &data_dir,
        Control::new(
            true,  // delay_first — the desync trigger
            false, // the same server lives — the re-hello is answered ok
            3,     // the third heartbeat carries the stop directive
            false,
        ),
    );
    let mut worker = spawn_worker_under(
        &data_dir,
        &agent_dir,
        "s1",
        &[("PI_RUST_WORKER_HEARTBEAT_MS", "300")],
    );
    let code = worker.wait_exit(Duration::from_secs(15));
    assert_eq!(
        code,
        Some(0),
        "the worker resynced, received the stop directive and closed clean\nstderr:\n{}",
        worker.text()
    );
    // The resync is visible in the worker's own log (the pre-fix wedge
    // has no resync line — the trace discriminates).
    assert!(
        worker.text_has("resynced"),
        "the worker logged its resync: {}",
        worker.text()
    );
    server.stop();
}

/// **W-26 — a refused re-hello is the stale-worker exit (fix-round-1
/// #2):** the first heartbeat's answer is late (the connection-level
/// failure) and the server's NEXT hello is REFUSED (the restart shape:
/// no record of this worker). The worker must drop the dead channel,
/// reconnect, re-hello — and exit NON-ZERO via the designed stale-worker
/// route (pre-fix it kept its dead channel forever — an invisible orphan
/// holding the session's lock while a fresh server knew nothing of it).
/// The exit code is observable: the test owns the worker process.
#[test]
fn e2e_a_refused_rehello_is_the_stale_worker_exit() {
    let data_dir = temp_dir("stale");
    let agent_dir = temp_dir("stale-ag");
    let server = spawn_control_server(
        &data_dir,
        Control::new(
            true, // delay_first — the connection-level failure
            true, // the restart shape: no record of the worker
            0, false,
        ),
    );
    let mut worker = spawn_worker_under(
        &data_dir,
        &agent_dir,
        "s1",
        &[("PI_RUST_WORKER_HEARTBEAT_MS", "300")],
    );
    let code = worker.wait_exit(Duration::from_secs(15));
    assert_eq!(
        code,
        Some(1),
        "the refused re-hello exits the stale worker NON-ZERO\nstderr:\n{}",
        worker.text()
    );
    assert!(
        worker.text_has("the server refused the re-hello"),
        "the worker names the refusal (the route is visible): {}",
        worker.text()
    );
    server.stop();
}

/// **W-27 — the server-silence close is reachable (fix-round-1 #3):** a
/// server that lives but answers NOTHING (the probe's ping lands as
/// `TimedOut` = "alive" — p4's "a server that lives but stalls"; every
/// heartbeat times out; the resync's re-hello times out too) must trip
/// the worker's server-silence close (p4's `SERVER_SILENCE_MS` — here
/// shortened to 1.5 s). Pre-fix the silence clock reset on EVERY
/// failure (`*first_failure.get_or_insert(now) = now`), `silent` was
/// always 0, and the close was dead code — the worker looped forever.
/// Post-fix it exits once the FIRST failure's age passes the knob.
#[test]
fn e2e_a_silent_server_trips_the_server_silence_close() {
    let data_dir = temp_dir("silence");
    let agent_dir = temp_dir("silence-ag");
    let server = spawn_control_server(
        &data_dir,
        Control::new(false, false, 0, true), // the server lives; nothing past hello #1 is answered
    );
    let mut worker = spawn_worker_under(
        &data_dir,
        &agent_dir,
        "s1",
        &[
            ("PI_RUST_WORKER_HEARTBEAT_MS", "300"),
            ("PI_RUST_WORKER_SERVER_SILENCE_MS", "1500"),
        ],
    );
    let code = worker.wait_exit(Duration::from_secs(20));
    assert_eq!(
        code,
        Some(0),
        "the server-silence close fires + the close settles (exit 0)\nstderr:\n{}",
        worker.text()
    );
    assert!(
        worker.text_has("server stayed silent"),
        "the worker names the silence close: {}",
        worker.text()
    );
    server.stop();
}
