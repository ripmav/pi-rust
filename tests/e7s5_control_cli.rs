//! E7S5 — the control CLI e2e: `pi-rust start|stop|restart|list|paths`
//! as the test drives them — the lifecycle arc (start → status/list/paths
//! answer → restart → stop, A1–A4), the exit codes (start while running
//! = 1, stop when not running = 1, the queries with no server = 1), the
//! pid-file contract (a live recorded pid refuses `start` even while the
//! socket is silent — the crash-looping-child case; a stale recorded pid
//! is replaced), and the stop-request-file mechanism (the Windows stop —
//! its poller runs on EVERY platform, so this file proves it here too;
//! the `stop` command's Windows path exercises the same file through
//! the Windows CI runner).
//!
//! The story's acceptance (docs/epics.md — Epic E7): "`start`/`stop`/
//! `restart`/`status`/`list`/`paths` subcommands talking the socket;
//! diff-tested CLI doc". The channel commands' server side is the
//! E7S2 daemon's own hold (`list` = the existing session listing over
//! the store roots, `paths` = the resolved layout — the canonical E7S6
//! kinds since E7S6); the unit tests (arg parsing, the human
//! formatters, the pid-file claim/removal, the stop outcome) live in
//! `src/server_control.rs` + `src/server_supervisor.rs` `mod tests`; the
//! matrix is `docs/tests/e7s5-server-control-cli.md`.
//!
//! Harness notes:
//! - Every `pi-rust` invocation captures stdout AND stderr through
//!   TEMP FILES, and the wait is BOUNDED (the bug-5 fixes — run
//!   51359294143: the windows-latest suite burned 31 min in an
//!   unbounded `wait_with_output` on a `start` call; 3 of the 5 tests
//!   passed, the 2 invoking `pi-rust start` hung). The pipe lesson:
//!   `start` spawns `supervise` with stderr INHERITED (the supervised
//!   chain must outlive its spawner — a pipe owned by the CLI process
//!   would fail every later lifecycle write), and a stdout PIPE never
//!   reaches EOF on Windows when the CLI spawns the long-lived chain —
//!   CreateProcess hands every inheritable handle to the child (POSIX's
//!   CLOEXEC discipline does not exist there), so the pipe's write end
//!   survives inside `supervise`/`serve` after `start` exits and the
//!   capture's read blocks forever. A file has no EOF semantics; the
//!   bounded wait (the per-invocation [`RUN_CLI_TIMEOUT`]) fails the
//!   test naming the invocation instead of hanging the suite (the
//!   product's own worst paths sit below it: start ≤ ~95 s, stop ≤
//!   ~35 s). The refusal tests additionally assert the lines the
//!   supervisor itself wrote to the stderr file.
//! - The serve pid comes from the `status` payload / the start
//!   confirmation; the supervisor pid from `<data-dir>/supervisor.pid`
//!   (the contract's name — pinned here, the E7S3 module owns the code).
//! - Platform gating follows the e7s3 pattern: the POSIX signal/group
//!   assertions are `#[cfg(unix)]`; the stop-request mechanism is
//!   cross-platform (the poller); the Windows pid liveness uses
//!   `tasklist /FO CSV` with the pid matched as a WHOLE second field
//!   (the e7s3 `hard_kill_pid` posture's reader twin — the old
//!   digits-matching-anywhere reading false-positived on the mem-usage
//!   column, the bug-review question 7; a spawn failure or a non-zero
//!   exit reads as NOT alive, never a silent "alive").
//! - Determinism on loaded CI runners: every wait polls with a generous
//!   budget (30 s ready / 10 s gone / 120 s per invocation); no long
//!   sleeps — and every wait is BOUNDED with a failure message naming
//!   the phase: the [`phase`] markers turn any bounded failure into a
//!   named phase (cargo prints a failed test's captured output).

use pi_rust::server::{exchange, socket_path, Exchange, Request, ServerChannel, Take};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_pi-rust");

/// The ready/refusal poll budget (the e7s2/e7s3 loaded-runner posture).
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a "the process is gone" wait is given (the stop already
/// bounded its own wait — this is the test's independent proof).
const GONE_TIMEOUT: Duration = Duration::from_secs(10);

/// The per-invocation bound for one `pi-rust` call (bug-5 fix — run
/// 51359294143's windows hang): every CLI path is bounded in the
/// product itself (start ≤ ~95 s — the 90 s serving deadline + one
/// probe; stop ≤ ~35 s — the 30 s stop deadline + a probe), so a call
/// past this bound is hung — the child is killed and the test FAILS
/// naming the invocation. A test fails in ~2 min, never hangs. The one
/// composed worst case: `restart` = stop + start in ONE call (a stop near
/// the 30 s deadline + a start near 90 s ≈ 121-122 s — marginally over
/// this bound); no test drives it (restarts run against healthy/cold
/// dirs — seconds); even then, a NAMED failure, not a hang.
const RUN_CLI_TIMEOUT: Duration = Duration::from_secs(120);

/// The per-phase progress marker (bug-5 instrumentation): cargo prints
/// a FAILED test's captured output, so the markers turn any bounded
/// failure into a named phase (run 51359294143 showed 31 minutes of
/// silence after "running 5 tests" — the markers say exactly where the
/// test was). Cheap: one `eprintln!` per phase.
fn phase(what: &str) {
    eprintln!("[e7s5] phase: {what}");
}

/// A SHORT temp dir on purpose (the E7S1 rule — the data dir + the
/// server's temporary socket name must fit the socket-path limit; the
/// E7S6 short link covers deep data dirs — this suite keeps the short
/// shape): `pi-e7s5-e2e-<tag>-<6hex>` is ≤ 25 for every BINDING tag
/// below (`lc`/`pid`/`stf`/`uns`/`srq` — temp ≤ 100, margin ≥ 3); the
/// agent dirs never bind (the socket lives in the data dir). The 6 hex
/// digits keep the dirs unique per run.
fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pi-e7s5-e2e-{}-{}",
        tag,
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A temp dir path that is NOT created (the e7s1 pattern) — the cold
/// start's data dir: the `start` → `supervise` → `serve` chain creates
/// it privately (0700), the true first-run shape (A1).
fn temp_dir_uncreated(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "pi-e7s5-e2e-{}-{}",
        tag,
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    ))
}

/// The supervisor pid-file path (the E7S5 contract's name — the E7S3
/// module owns the code; the test pins the name + location).
fn supervisor_pid_file(data_dir: &Path) -> PathBuf {
    data_dir.join("supervisor.pid")
}

/// The stop-request path (the E7S5 contract's name).
fn stop_request_file(data_dir: &Path) -> PathBuf {
    data_dir.join("stop.request")
}

/// The recorded supervisor pid (None = absent/unparseable).
fn read_pid_file(data_dir: &Path) -> Option<u32> {
    let content = std::fs::read_to_string(supervisor_pid_file(data_dir)).ok()?;
    content.split_whitespace().next()?.parse().ok()
}

/// A pid that is dead AND reaped (a spawned short-lived child) — the
/// stale-pid cleanup's input (the reuse window is negligible; the test
/// runs immediately).
fn dead_pid() -> u32 {
    #[cfg(unix)]
    let mut child = Command::new("true").spawn().unwrap();
    #[cfg(windows)]
    let mut child = Command::new("cmd.exe")
        .args(["/C", "exit 0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    let _ = child.wait();
    pid
}

/// Whether a pid is alive (cross-platform): POSIX `kill -0` (the e7s2/
/// e7s3 posture — the `kill` binary); Windows `tasklist /FI` (present
/// in System32 on every Windows — there is NO `kill.exe` there, the
/// e7s3 bug-review finding 2's reader twin).
fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            // The gone-pid error line is noise (the exit code is the
            // signal) — suppressed for a clean test log.
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        // `tasklist /FO CSV` — the pid matched as a WHOLE second CSV
        // field: the old digits-matching-anywhere reading
        // false-positived on the mem-usage column ("12,345 K" contains
        // "1234" — the bug-review question 7 → a flaky "alive" →
        // `wait_gone` burned its bound on a dead pid). A spawn failure
        // or a non-zero exit reads as NOT alive (never a silent
        // "alive" — the post-wait assertion is the honest proof).
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output();
        match out {
            Err(_) => false,
            Ok(o) if !o.status.success() => false,
            Ok(o) => {
                let needle = format!(",\"{pid}\",");
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|line| line.contains(&needle))
            }
        }
    }
}

/// Polls until `pid` is gone (or the bound expires — the assertion then
/// fails; no long sleeps).
fn wait_gone(pid: u32) {
    let deadline = Instant::now() + GONE_TIMEOUT;
    while pid_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The session fixtures (DATA, not code — the e7s2 fixture pattern):
/// one JSONL v3 file per `(id, name)` pair (the header line the store's
/// listing reads; a `session_info` line carries the name when asked).
fn write_sessions(agent_dir: &Path, specs: &[(&str, Option<&str>)]) {
    let sessions = agent_dir.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for (i, (id, name)) in specs.iter().enumerate() {
        let mut content = format!(
            "{}\n",
            json!({
                "type": "session",
                "version": 3,
                "id": id,
                "timestamp": "2026-12-17T00:00:00.000Z",
                "cwd": std::env::temp_dir().to_string_lossy(),
            })
        );
        if let Some(name) = name {
            content.push_str(&format!(
                "{}\n",
                json!({"type": "session_info", "name": name})
            ));
        }
        std::fs::write(sessions.join(format!("s{i}.jsonl")), content).unwrap();
    }
}

/// One `pi-rust` invocation: stdout AND stderr captured through temp
/// FILES (the bug-5 fixes — see the module doc's harness notes: a
/// stdout pipe never reaches EOF on Windows when the CLI spawns the
/// long-lived supervise chain — the inherited-handle leak — and an
/// unbounded wait hangs the suite), the wait BOUNDED by
/// [`RUN_CLI_TIMEOUT`]. The env markers are removed (the e7s2/e7s3
/// posture — the explicit `--data-dir`/`--agent-dir` flags drive the
/// run).
struct CliOut {
    success: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run_cli(args: &[&str]) -> CliOut {
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let out_path = std::env::temp_dir().join(format!("pi-e7s5-out-{tag}.log"));
    let err_path = std::env::temp_dir().join(format!("pi-e7s5-err-{tag}.log"));
    let out_file = std::fs::File::create(&out_path).expect("create the stdout capture");
    let err_file = std::fs::File::create(&err_path).expect("create the stderr capture");
    let mut child = Command::new(BIN)
        .args(args)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()
        .expect("spawn pi-rust");
    // The BOUNDED wait (bug-5 fix): try_wait polling — on expiry the
    // child is killed and the failure names the invocation (the
    // [`phase`] markers printed above say where the test was). Killing
    // the CLI does NOT reach a detached supervise chain — the Cleanup
    // guard's stop backstop owns that on a failed test.
    let deadline = Instant::now() + RUN_CLI_TIMEOUT;
    let status = loop {
        match child.try_wait().expect("try_wait on pi-rust") {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "pi-rust {args:?} did not exit within {RUN_CLI_TIMEOUT:?} — killed \
                         (the phase markers above name where the test hung)"
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let stdout = std::fs::read_to_string(&out_path).unwrap_or_default();
    let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);
    CliOut {
        success: status.success(),
        code: status.code(),
        stdout,
        stderr,
    }
}

/// The serve pid named in a start/restart confirmation ("the server
/// serves (pid N)" — the e7s3 served-line parser's twin).
fn confirmation_pid(stdout: &str) -> u32 {
    let start = stdout
        .find("(pid ")
        .unwrap_or_else(|| panic!("the confirmation names the pid: {stdout}"))
        + "(pid ".len();
    let end = start
        + stdout[start..]
            .find(')')
            .unwrap_or_else(|| panic!("the confirmation closes the pid: {stdout}"));
    stdout[start..end]
        .parse()
        .unwrap_or_else(|e| panic!("the confirmation's pid is a number ({e}): {stdout}"))
}

/// `status --json` (asserts success; the payload).
fn status_json(data_dir: &Path) -> Value {
    let out = run_cli(&[
        "status",
        "--data-dir",
        &data_dir.display().to_string(),
        "--json",
    ]);
    assert!(out.success, "status answers: {}{}", out.stdout, out.stderr);
    serde_json::from_str(out.stdout.trim())
        .unwrap_or_else(|e| panic!("the status answer is no JSON ({e}): {}", out.stdout))
}

/// Waits until `status --data-dir <dir> --json` answers (the e7s3
/// fail-fast shape: a dead child's panic names its state); returns the
/// payload.
fn wait_ready(data_dir: &Path, mut child: Option<&mut Child>) -> Value {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let out = run_cli(&[
            "status",
            "--data-dir",
            &data_dir.display().to_string(),
            "--json",
        ]);
        if out.success {
            return serde_json::from_str(out.stdout.trim())
                .unwrap_or_else(|e| panic!("the status answer is no JSON ({e})"));
        }
        if let Some(child) = child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => panic!(
                    "the child died before becoming ready: {status} (data dir {})",
                    data_dir.display()
                ),
                Ok(None) => {}
                Err(e) => panic!("watching the child: {e}"),
            }
        }
        assert!(
            Instant::now() < deadline,
            "the server did not answer `status` within {READY_TIMEOUT:?} (data dir {})",
            data_dir.display()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Waits until a spawned child exits within `bound` (the e7s3 refusal
/// bound's shape — a process still running past the bound fails the
/// test; `what` names the phase in the failure).
fn wait_exit_bounded(child: &mut Child, bound: Duration, what: &str) -> ExitStatus {
    let deadline = Instant::now() + bound;
    loop {
        match child.try_wait().expect("try_wait on the child") {
            Some(status) => return status,
            None => {
                assert!(
                    Instant::now() < deadline,
                    "{what}: the child is still running after {bound:?}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// The channel is released (the library `ping` → nobody — the
/// cross-platform lock-released proof; the e7s2/e7s3 posture).
fn assert_channel_released(data_dir: &Path) {
    match exchange(
        &socket_path(data_dir),
        &Request::new("ping", json!({})),
        Duration::from_secs(10),
    )
    .unwrap()
    {
        Exchange::NobodyHeld => {}
        other => panic!("the channel is still held: {other:?}"),
    }
}

/// The lock is re-takeable (the A2 proof — the library take; POSIX:
/// the socket file is free, Windows: the pipe's name is free).
fn assert_lock_retakeable(data_dir: &Path) {
    match ServerChannel::take(data_dir).expect("the take after a stop") {
        Take::Taken(channel) => drop(channel),
        Take::Held => panic!("the lock is not re-takeable (a live holder?)"),
    }
}

/// The panic-hygiene guard (the e7s3/e7s4 harness pattern's lean twin):
/// the tests clean up explicitly on their happy paths; THIS fires only
/// while unwinding (`std::thread::panicking()`) — a best-effort CLI
/// `stop` (the product's own path, bounded), then the pid-file backstop
/// (a live supervisor the stop did not reach — TERM it; POSIX: the
/// watcher kills the group), then the direct child's kill (the group
/// form on POSIX — the e7s3 guard's order: a hard-killed supervisor must
/// not orphan its serve child), then the dirs. What this guarantees is
/// NO CROSS-TEST INTERFERENCE, not zero orphans: later tests use unique
/// dirs (the 6-hex tags), so a leftover cannot collide with them — but
/// the backstop relies on the product's graceful stop/TERM path, and a
/// WEDGED supervisor on Windows (taskkill /F) orphans its serve child:
/// the wedged-supervisor orphan class is documented, not prevented.
struct Cleanup {
    data_dir: PathBuf,
    agent_dir: PathBuf,
    /// A DIRECT child the guard can kill (the unsupervised serve — the
    /// CLI `stop` cannot reach it); `None` for the CLI-driven tests
    /// (the pid file + the CLI stop are the handles).
    child: Option<Child>,
    /// The direct child was reaped explicitly (the guard then skips its
    /// own kill/wait — the pid-reuse race, the e7s3 guard rule).
    exited: bool,
}

impl Cleanup {
    fn new(data_dir: PathBuf, agent_dir: PathBuf) -> Self {
        Cleanup {
            data_dir,
            agent_dir,
            child: None,
            exited: false,
        }
    }

    /// Attach a direct child (the unsupervised serve) — the guard kills
    /// it while unwinding.
    fn with_child(mut self, child: Child) -> Self {
        self.child = Some(child);
        self
    }

    /// Mark the direct child reaped explicitly (the guard skips it).
    fn mark_exited(&mut self) {
        self.exited = true;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return; // the test cleaned up explicitly (the happy path)
        }
        let dir = self.data_dir.display().to_string();
        // The CLI stop first (the product's own path — bounded; the
        // unsupervised case refuses harmlessly).
        let _ = run_cli(&["stop", "--data-dir", &dir]);
        // The pid-file backstop: a live supervisor the stop did not
        // reach (POSIX: SIGTERM — the watcher kills the child's group;
        // Windows: taskkill /F — the teardown posture, e7s3's rule).
        if let Some(pid) = read_pid_file(&self.data_dir) {
            #[cfg(unix)]
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status();
            #[cfg(not(unix))]
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .status();
        }
        // The direct child (the group form on POSIX while it is alive —
        // the e7s3 guard's order: the zombie keeps the pgid reserved).
        if let Some(child) = &mut self.child {
            if !self.exited {
                #[cfg(unix)]
                let _ = Command::new("kill")
                    .args(["-KILL", &format!("-{}", child.id())])
                    .status();
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let _ = std::fs::remove_dir_all(&self.data_dir);
        let _ = std::fs::remove_dir_all(&self.agent_dir);
    }
}

/// The acceptance e2e (A1–A4): cold `start` (the confirmation + the pid
/// file), `status`/`list`/`paths` answering (human + `--json`), the
/// second `start` refused while running, `restart` yielding a NEW
/// serving server, `stop` taking the supervisor + the serve child down
/// (processes gone, pid file gone, lock re-takeable), the not-running /
/// no-server exit codes, and `restart` from cold = start.
#[test]
fn e2e_control_lifecycle_start_status_list_paths_restart_stop() {
    // The cold start's data dir is NOT pre-created (the e7s1 pattern):
    // the `start` → `supervise` → `serve` chain creates it privately
    // (0700) — the true first-run shape (A1).
    let data_dir = temp_dir_uncreated("lc");
    let agent_dir = temp_dir("lc-agent");
    // The panic-hygiene guard (the happy path cleans up explicitly —
    // the guard's drop is then a no-op).
    let _cleanup = Cleanup::new(data_dir.clone(), agent_dir.clone());
    write_sessions(
        &agent_dir,
        &[
            ("e7s5-alpha", Some("Alpha session")),
            ("e7s5-beta", None),
            ("e7s5-gamma", None),
        ],
    );
    let dir = data_dir.display().to_string();
    let agent = agent_dir.display().to_string();

    // A1: the cold start — exit 0, the confirmation names the serve pid,
    // the pid file names the supervisor.
    phase("lifecycle: cold start — pi-rust start spawned, awaiting the serving confirmation");
    let started = run_cli(&["start", "--data-dir", &dir, "--agent-dir", &agent]);
    assert!(
        started.success,
        "the cold start exits 0: {}{}",
        started.stdout, started.stderr
    );
    let pid1 = confirmation_pid(&started.stdout);
    let sup_pid = read_pid_file(&data_dir).expect("the pid file names the supervisor");
    assert!(pid_alive(sup_pid), "the recorded supervisor is alive");
    phase("lifecycle: start confirmed (serve pid {pid1}, supervisor pid {sup_pid}) — status/list/paths queries");

    // A4 (regression): `status` answers — the payload's pid is the
    // confirmation's pid; the store is the fixture's.
    let payload = status_json(&data_dir);
    assert_eq!(payload["pid"], json!(pid1));
    assert_eq!(payload["session_count"], json!(3));

    // A4: `list` — the human table + the `--json` passthrough (the
    // `--list-sessions` field set, D-5).
    let list = run_cli(&["list", "--data-dir", &dir]);
    assert!(list.success, "list answers: {}", list.stderr);
    assert!(list.stdout.starts_with("3 sessions\n"), "{}", list.stdout);
    for expect in ["e7s5-alpha", "Alpha session", "e7s5-beta", "entries"] {
        assert!(
            list.stdout.contains(expect),
            "the table lacks {expect}: {}",
            list.stdout
        );
    }
    let list_json = run_cli(&["list", "--data-dir", &dir, "--json"]);
    assert!(list_json.success);
    let sessions: Vec<Value> = serde_json::from_str(list_json.stdout.trim())
        .unwrap_or_else(|e| panic!("the list answer is no JSON array ({e})"));
    assert_eq!(sessions.len(), 3);
    for s in &sessions {
        for key in [
            "file",
            "id",
            "cwd",
            "name",
            "parentSession",
            "updated",
            "entries",
        ] {
            assert!(s.get(key).is_some(), "the row lacks {key}: {s}");
        }
    }
    assert!(
        sessions
            .iter()
            .any(|s| s["id"] == json!("e7s5-alpha") && s["name"] == json!("Alpha session")),
        "the named session: {sessions:?}"
    );

    // A4: `paths` — the resolved set (the canonical E7S6 layout — the
    // four kinds + the config-path components + the store + the socket +
    // the pid-file location), human + `--json`.
    let paths = run_cli(&["paths", "--data-dir", &dir]);
    assert!(paths.success, "paths answers: {}", paths.stderr);
    for expect in [
        "data dir",
        "agent dir",
        "settings",
        "mcp",
        "auth",
        "store",
        "socket",
    ] {
        assert!(
            paths.stdout.contains(expect),
            "the rows lack {expect}: {}",
            paths.stdout
        );
    }
    let paths_json = run_cli(&["paths", "--data-dir", &dir, "--json"]);
    assert!(paths_json.success);
    let p: Value = serde_json::from_str(paths_json.stdout.trim())
        .unwrap_or_else(|e| panic!("the paths answer is no JSON ({e})"));
    assert_eq!(Path::new(p["data_dir"].as_str().unwrap()), data_dir);
    assert_eq!(Path::new(p["agent_dir"].as_str().unwrap()), agent_dir);
    assert_eq!(
        Path::new(p["socket"].as_str().unwrap()),
        socket_path(&data_dir)
    );
    assert_eq!(
        Path::new(p["settings_path"].as_str().unwrap()),
        agent_dir.join("settings.json")
    );
    assert_eq!(
        Path::new(p["mcp_path"].as_str().unwrap()),
        agent_dir.join("mcp.json")
    );
    assert_eq!(
        Path::new(p["auth_path"].as_str().unwrap()),
        agent_dir.join("auth.json")
    );
    assert_eq!(
        Path::new(p["store_path"].as_str().unwrap()),
        agent_dir.join("sessions")
    );

    // A1's second half: the second `start` while running → exit 1, the
    // clear "already runs" message (the channel-answering case; the
    // pid-file-live-but-silent case is the next test).
    phase("lifecycle: second start — expecting the 'already runs' refusal");
    let second = run_cli(&["start", "--data-dir", &dir, "--agent-dir", &agent]);
    assert_eq!(second.code, Some(1), "the second start refuses");
    assert!(
        second.stderr.contains("already runs"),
        "the refusal names it: {}",
        second.stderr
    );

    // A3: `restart` — the NEW serving server (the pid changes; the
    // store survives; the queries still answer).
    phase("lifecycle: restart — expecting a NEW serving server");
    let restarted = run_cli(&["restart", "--data-dir", &dir, "--agent-dir", &agent]);
    assert!(
        restarted.success,
        "the restart exits 0: {}{}",
        restarted.stdout, restarted.stderr
    );
    let pid2 = confirmation_pid(&restarted.stdout);
    assert_ne!(pid2, pid1, "the restarted server is a NEW process");
    let payload2 = status_json(&data_dir);
    assert_eq!(payload2["pid"], json!(pid2));
    assert_eq!(payload2["session_count"], json!(3));
    let list2 = run_cli(&["list", "--data-dir", &dir, "--json"]);
    assert!(list2.success);
    assert_eq!(
        serde_json::from_str::<Vec<Value>>(list2.stdout.trim())
            .unwrap()
            .len(),
        3
    );

    phase("lifecycle: restart confirmed (serve pid {pid2}) — queries over the new server");

    // A2: `stop` — exit 0; the supervisor AND the serve child are gone;
    // the pid file is gone; the lock is released and re-takeable.
    phase("lifecycle: stop — expecting supervisor + child gone, lock released");
    let stopped = run_cli(&["stop", "--data-dir", &dir]);
    assert!(
        stopped.success,
        "the stop exits 0: {}{}",
        stopped.stdout, stopped.stderr
    );
    assert!(stopped.stdout.contains("stopped"), "{}", stopped.stdout);
    wait_gone(sup_pid);
    assert!(
        !pid_alive(sup_pid),
        "the supervisor is gone (pid {sup_pid})"
    );
    wait_gone(pid2);
    assert!(!pid_alive(pid2), "the serve child is gone (pid {pid2})");
    assert!(
        !supervisor_pid_file(&data_dir).exists(),
        "the clean exit removed the pid file"
    );
    #[cfg(unix)]
    assert!(
        !socket_path(&data_dir).exists(),
        "the graceful shutdown released the lock (the socket file is gone)"
    );
    assert_channel_released(&data_dir);
    assert_lock_retakeable(&data_dir);
    phase("lifecycle: supervisor + child gone, lock released — not-running / no-server exit codes");

    // A2's tail: `stop` when not running → exit 1, the clear message.
    let stop_again = run_cli(&["stop", "--data-dir", &dir]);
    assert_eq!(stop_again.code, Some(1), "the second stop refuses");
    assert!(
        stop_again.stderr.contains("not running"),
        "the message names it: {}",
        stop_again.stderr
    );

    // A4's tail: the queries with no server → exit 1 each.
    for cmd in ["status", "list", "paths"] {
        let out = run_cli(&[cmd, "--data-dir", &dir]);
        assert_eq!(out.code, Some(1), "{cmd} with no server exits 1");
        assert!(
            out.stderr.contains("server not running"),
            "{cmd} names it: {}",
            out.stderr
        );
    }

    // A3's tail: `restart` from cold = start (a NEW pid, serving).
    phase("lifecycle: cold restart = start");
    let cold = run_cli(&["restart", "--data-dir", &dir, "--agent-dir", &agent]);
    assert!(
        cold.success,
        "the cold restart starts: {}{}",
        cold.stdout, cold.stderr
    );
    let pid3 = confirmation_pid(&cold.stdout);
    assert_ne!(pid3, pid2, "the cold restart is a NEW process");
    assert_eq!(status_json(&data_dir)["pid"], json!(pid3));
    // The guard's stop (the Drop-less explicit tail — the dirs go with
    // the guard regardless).
    phase("lifecycle: final stop");
    let stopped3 = run_cli(&["stop", "--data-dir", &dir]);
    assert!(
        stopped3.success,
        "the final stop exits 0: {}",
        stopped3.stderr
    );
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&agent_dir);
}

/// A1's crash-looping-child case (the scope's "pid file live, socket
/// silent → still refuses" — deterministic: the test writes its OWN
/// live pid into the pid file; no server exists anywhere) + the
/// stale-pid cleanup (a DEAD recorded pid is replaced — `start`
/// proceeds and the pid file ends up naming the new supervisor).
#[test]
fn e2e_start_refuses_when_pid_file_live_and_socket_silent() {
    let data_dir = temp_dir("pid");
    let agent_dir = temp_dir("pid-agent");
    let _cleanup = Cleanup::new(data_dir.clone(), agent_dir.clone());
    let dir = data_dir.display().to_string();
    let agent = agent_dir.display().to_string();

    // The live-pid refusal: the channel is silent (no server was ever
    // started — the crash-loop shape), the pid file names a LIVE
    // process (the test's own — the trust is the OS user, the 0700 dir).
    phase("pid-file: live-pid refusal — start must refuse");
    std::fs::write(
        supervisor_pid_file(&data_dir),
        format!("{}\n", std::process::id()),
    )
    .unwrap();
    let refused = run_cli(&["start", "--data-dir", &dir, "--agent-dir", &agent]);
    assert_eq!(refused.code, Some(1), "the live pid file refuses the start");
    assert!(
        refused.stderr.contains("already runs"),
        "the refusal names it: {}",
        refused.stderr
    );
    assert!(
        refused.stderr.contains("supervisor pid"),
        "the refusal names the supervisor: {}",
        refused.stderr
    );
    // The refusal changed nothing (no socket, no serve, the pid file
    // untouched — `start` never removes it).
    assert!(!socket_path(&data_dir).exists());
    assert!(read_pid_file(&data_dir).is_some());

    // The stale-pid cleanup: a DEAD recorded pid is replaced — `start`
    // proceeds (the crash-loop case's mirror: a crashed supervisor's
    // leftover does not block the next start).
    phase("pid-file: stale-pid cleanup — start must proceed + replace the file");
    let dead = dead_pid();
    std::fs::write(supervisor_pid_file(&data_dir), format!("{dead}\n")).unwrap();
    let started = run_cli(&["start", "--data-dir", &dir, "--agent-dir", &agent]);
    assert!(
        started.success,
        "the stale pid file is replaced: {}{}",
        started.stdout, started.stderr
    );
    confirmation_pid(&started.stdout);
    let sup_pid = read_pid_file(&data_dir).expect("the pid file names the new supervisor");
    assert_ne!(sup_pid, dead, "the stale file was replaced");
    assert!(pid_alive(sup_pid), "the new supervisor is alive");
    // Cleanup (the guard-less explicit stop — the test owns the dirs).
    phase("pid-file: cleanup stop");
    let stopped = run_cli(&["stop", "--data-dir", &dir]);
    assert!(stopped.success, "the stop exits 0: {}", stopped.stderr);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&agent_dir);
}

/// The stop-request-file mechanism (the E7S5 Windows stop — its poller
/// runs on EVERY platform, so this test proves the mechanism's core
/// here: the file is consumed, the supervisor exits clean, the serve
/// child dies, the pid file goes, the lock releases). The `stop` command
/// itself writes this file on the Windows CI runner (the command's
/// platform branch); POSIX `stop` takes the SIGTERM path (the lifecycle
/// test above).
#[test]
fn e2e_stop_request_file_stops_the_supervisor_gracefully() {
    let data_dir = temp_dir("stf");
    let agent_dir = temp_dir("stf-agent");
    // The guard's CLI-stop backstop covers a panic before the stop
    // request (the pid file names the supervisor); after the request
    // the supervisor is already gone (the guard's stop is a no-op).
    let _cleanup = Cleanup::new(data_dir.clone(), agent_dir.clone());
    // `supervise` spawned directly (the e7s3 harness shape — the test
    // holds the Child; the pid file + the stop file are the contract's).
    phase("stop-request: spawning supervise directly");
    let mut child = Command::new(BIN)
        .args([
            "supervise",
            "--data-dir",
            &data_dir.display().to_string(),
            "--agent-dir",
            &agent_dir.display().to_string(),
        ])
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pi-rust supervise");
    let payload = wait_ready(&data_dir, Some(&mut child));
    let serve_pid = payload["pid"].as_u64().expect("the payload's pid") as u32;
    let sup_pid = read_pid_file(&data_dir).expect("the pid file names the supervisor");
    phase("stop-request: serving confirmed — writing the stop.request");

    // The stop request (what `stop` writes on Windows — the poller
    // consumes it on every platform).
    std::fs::write(stop_request_file(&data_dir), format!("{sup_pid}\n")).unwrap();

    // The supervisor exits CLEAN (0 — the graceful path; the bound is
    // the loaded-runner posture).
    phase("stop-request: waiting for the supervisor's clean exit");
    let status = wait_exit_bounded(
        &mut child,
        READY_TIMEOUT,
        "the stop request did not stop the supervisor",
    );
    assert!(
        status.success(),
        "the graceful stop exits clean (got {status})"
    );
    // The pid file is gone (the own-pid removal) + the request consumed.
    assert!(
        !supervisor_pid_file(&data_dir).exists(),
        "the clean exit removed the pid file"
    );
    assert!(
        !stop_request_file(&data_dir).exists(),
        "the poller consumed the stop request"
    );
    // The serve child is gone + the channel released + the lock
    // re-takeable (the cross-platform proofs).
    phase("stop-request: supervisor gone — child gone, channel released, lock retakeable");
    wait_gone(serve_pid);
    assert!(!pid_alive(serve_pid), "the serve child is gone");
    assert_channel_released(&data_dir);
    assert_lock_retakeable(&data_dir);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&agent_dir);
}

/// The startup-cleanup ordering (the review Q1): a REFUSED second
/// supervisor must NOT delete a `stop.request` pending for the LIVE
/// first supervisor — pre-fix the removal ran BEFORE the pid claim, so
/// the refusal's own startup deleted the live supervisor's stop ask (a
/// `stop` then timed out on a healthy server). The fix clears the
/// request only AFTER a successful claim. Deterministic shape: the pid
/// file names a live stand-in (the test's own pid — the trust is the OS
/// user, the 0700 dir) with a stop.request beside it; the second
/// `supervise` refuses at the claim and the request SURVIVES.
#[test]
fn e2e_a_refused_second_supervisor_keeps_a_pending_stop_request() {
    let data_dir = temp_dir("srq");
    // NOTE: no Cleanup guard — the pid file names a stand-in (the test
    // process), NOT a live supervisor: the guard's CLI-stop backstop
    // would signal the harness itself. The refused `supervise` spawns
    // nothing and exits immediately (no orphan to guard); the cleanup
    // is explicit (a mid-test panic leaks the temp dir — harmless).
    std::fs::write(
        supervisor_pid_file(&data_dir),
        format!("{}\n", std::process::id()),
    )
    .unwrap();
    std::fs::write(
        stop_request_file(&data_dir),
        format!("{}\n", std::process::id()),
    )
    .unwrap();
    phase("srq: spawning the second supervise — expecting the pid-claim refusal");
    let mut child = Command::new(BIN)
        .args(["supervise", "--data-dir", &data_dir.display().to_string()])
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pi-rust supervise");
    let status = wait_exit_bounded(&mut child, READY_TIMEOUT, "the refused second supervisor");
    assert_eq!(
        status.code(),
        Some(1),
        "the second supervisor refuses at the pid claim"
    );
    phase("srq: refusal done — asserting the pending stop.request survived");
    assert!(
        stop_request_file(&data_dir).exists(),
        "the REFUSED second supervisor kept the stop request pending for the live \
         first supervisor (pre-fix the startup cleanup deleted it before the claim)"
    );
    assert!(
        supervisor_pid_file(&data_dir).exists(),
        "the refusal changed nothing else (the stand-in pid file stays)"
    );
    let _ = std::fs::remove_file(stop_request_file(&data_dir));
    let _ = std::fs::remove_file(supervisor_pid_file(&data_dir));
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// The documented limit: a server answering WITHOUT a live supervisor
/// pid file (a foreground `serve` — no supervisor, no pid file) is NOT
/// stoppable through `stop` (exit 1, the message names it), and
/// `restart` aborts with the stop's reason (starting would refuse
/// anyway). The e7s2 fixture pattern's foreground serve.
#[test]
fn e2e_stop_refuses_an_unsupervised_server() {
    let data_dir = temp_dir("uns");
    let agent_dir = temp_dir("uns-agent");
    let dir = data_dir.display().to_string();
    let agent = agent_dir.display().to_string();
    phase("unsupervised: spawning the foreground serve");
    let serve = Command::new(BIN)
        .args(["serve", "--data-dir", &dir, "--agent-dir", &agent])
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pi-rust serve");
    // The guard carries the direct child (the CLI `stop` cannot reach an
    // unsupervised server — the guard's kill is the only backstop).
    let mut _cleanup = Cleanup::new(data_dir.clone(), agent_dir.clone()).with_child(serve);
    wait_ready(
        &data_dir,
        Some(
            _cleanup
                .child
                .as_mut()
                .expect("the guard carries the serve child"),
        ),
    );
    // No pid file exists (the foreground serve never wrote one).
    assert!(read_pid_file(&data_dir).is_none());
    phase("unsupervised: ready — stop/restart must refuse");

    let stopped = run_cli(&["stop", "--data-dir", &dir]);
    assert_eq!(
        stopped.code,
        Some(1),
        "the unsupervised server refuses stop"
    );
    assert!(
        stopped.stderr.contains("not started under supervision"),
        "the message names it: {}",
        stopped.stderr
    );
    // `restart` aborts with the stop's reason (it would refuse anyway).
    let restarted = run_cli(&["restart", "--data-dir", &dir, "--agent-dir", &agent]);
    assert_eq!(restarted.code, Some(1), "the restart aborts");
    assert!(
        restarted.stderr.contains("not started under supervision"),
        "the restart names the stop's reason: {}",
        restarted.stderr
    );
    // The foreground server kept serving (the refusal did not disturb
    // it) — then the test stops it (the e7s2 pattern: POSIX SIGTERM,
    // Windows kill — the kernel frees the pipe's name).
    phase("unsupervised: stopping the foreground serve");
    let payload = status_json(&data_dir);
    assert!(payload["pid"].is_number());
    #[cfg(unix)]
    {
        let kill = Command::new("kill")
            .args([
                "-TERM",
                &_cleanup.child.as_ref().expect("child").id().to_string(),
            ])
            .status()
            .expect("spawn kill -TERM");
        assert!(kill.success());
    }
    #[cfg(not(unix))]
    {
        let _ = Command::new("taskkill")
            .args([
                "/PID",
                &_cleanup.child.as_ref().expect("child").id().to_string(),
                "/F",
            ])
            .status();
    }
    let _ = _cleanup.child.as_mut().expect("child").wait();
    _cleanup.mark_exited();
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&agent_dir);
}

/// The help paths: every control subcommand's `--help` prints its usage
/// and exits 0 (the E7S2/E7S3 subcommands' shape — no side effects, no
/// spawn).
#[test]
fn e2e_control_help_is_clean() {
    phase("help: every control subcommand --help");
    for (cmd, usage) in [
        ("start", "Usage: pi-rust start"),
        ("stop", "Usage: pi-rust stop"),
        ("restart", "Usage: pi-rust restart"),
        ("list", "Usage: pi-rust list"),
        ("paths", "Usage: pi-rust paths"),
    ] {
        let out = run_cli(&[cmd, "--help"]);
        assert!(out.success, "{cmd} --help exits 0");
        assert!(
            out.stdout.contains(usage),
            "the usage line for {cmd}: {}",
            out.stdout
        );
        assert!(
            out.stdout.contains("--data-dir"),
            "the options for {cmd}: {}",
            out.stdout
        );
    }
}
