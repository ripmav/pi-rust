//! E7S3 — the supervisor e2e: `pi-rust supervise` (the D30 entry) as a
//! test-managed child (NO PTY, cross-platform), the `serve` child comes
//! up (`status` answers over the channel — the E7S2 e2e patterns), a
//! HARD-KILLED serve child is restarted by the supervisor (the first
//! backoff is 1 s — deterministic on loaded CI runners; the full
//! 1/2/4/8/16 schedule is unit-tested in `src/server_supervisor.rs`),
//! a build that will not start is REFUSED (a data dir that cannot work —
//! an existing FILE — is refused by the supervisor's OWN E7S5 pid phase
//! before any spawn — the start-check wording + the child's exit code +
//! the bound are unchanged; pre-E7S5 the serve child's take failed and
//! the supervisor ended with its code), a SECOND `supervise` on the SAME
//! data dir is REFUSED, not looped (since E7S5 the pid-file claim
//! refuses at startup — a live supervisor never coexists; the
//! start-check pid-match stays unit-tested; bug-review finding 1), and
//! the graceful supervisor shutdown (SIGTERM, POSIX) kills the child's
//! process group and releases the channel lock.
//!
//! The story's acceptance (docs/epics.md — Epic E7): "detached, leads a
//! process group, exponential backoff (1/2/4/8/16 s), `RESTART_EXIT`, a
//! start-check that refuses a build which will not start; e2e crash →
//! restart". The detach is the supervisor's OWN (it leads the group —
//! the test spawns the plain `supervise` process and kills IT, not a
//! shell); the serve child's pid comes from the `status` payload (the
//! supervisor spawned it — the test never holds its handle).
//!
//! Windows notes (the E7S1/E7S2 pattern): crash → restart is
//! cross-platform (the test kills the serve child by pid); the
//! graceful-signal + process-group assertions are `#[cfg(unix)]`
//! (Windows has no SIGTERM/setsid — the lean equivalent is documented
//! in `src/server_supervisor.rs`; a Windows child is stopped by killing
//! it, the kernel frees the pipe's name — the E7S1 path).
//!
//! Determinism on loaded CI runners: every wait polls with a generous
//! budget (30 s ready / 30 s restart / 15 s refusal — the refusal is
//! ALSO bounded from above: a broken build must NOT loop, so the test
//! fails if the supervisor is still running past the bound); the
//! assertions after "ready" run against a server that ANSWERED.

use pi_rust::server::{exchange, socket_path, Exchange, Request};
use serde_json::{json, Value};
use std::io::BufRead;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_pi-rust");

/// The ready/restart poll budget (the E7S2 e2e's loaded-runner
/// posture: a cold start is a process spawn + the channel bind —
/// milliseconds; the budget is for loaded CI runners).
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// The refusal bound: a build that will not start must be refused
/// QUICKLY (the first start dies in milliseconds; the p4 shape ends
/// with the child's code). A supervisor still running past this bound
/// is looping — the story's "it does not loop forever on a broken
/// build" — and the test fails.
const REFUSAL_TIMEOUT: Duration = Duration::from_secs(15);

/// A SHORT temp dir on purpose (the E7S1 rule — the data dir + the
/// server's temporary socket name must fit the socket-path limit; the
/// symlink fix is E7S6's). 6-hex keeps every binding dir ≤ 23 → the
/// temp socket path ≤ 101 on macOS (TMPDIR 49 + dir + 29 ≤ 103); the
/// `crash` tag is shortened to `crs` (dir 22 → path 100, margin 3).
fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pi-e7s3-e2e-{}-{}",
        tag,
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A spawned `supervise` child + its dirs: the guard kills + reaps the
/// supervisor and removes the dirs on drop (no orphans across a panic
/// either — the E7S2 pattern).
struct SupervisorChild {
    child: Child,
    data_dir: PathBuf,
    agent_dir: PathBuf,
    /// The supervisor was reaped explicitly (`reap`/`wait_exit_bounded`)
    /// — the Drop guard then skips its own kill/wait (the pid-reuse
    /// race).
    exited: bool,
    /// The supervisor's stderr lines (the piped runs): a reader thread
    /// feeds the vec as the lines arrive (the served gate reads it —
    /// the crash test must not kill the child before the supervisor
    /// has marked it served).
    log: Option<Arc<Mutex<Vec<String>>>>,
}

impl SupervisorChild {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Waits for the supervisor to exit; marks it exited (the guard then
    /// does not re-kill/re-wait the pid); returns the exit status.
    fn reap(&mut self) -> ExitStatus {
        let status = self.child.wait().expect("wait for the supervise child");
        self.exited = true;
        status
    }

    /// Waits until `status` answers (the serve child is up); returns the
    /// status payload (`--json`). Fails fast with the supervisor's own
    /// state when it died (a refusal at startup must not cost the full
    /// ready budget).
    fn wait_ready(&mut self) -> Value {
        self.wait_ready_except(None)
    }

    /// Waits until the supervisor EXITS within `bound` (the refusal
    /// bound — a build that will not start must be refused quickly, not
    /// looped); marks it exited; returns the exit status.
    fn wait_exit_bounded(&mut self, bound: Duration) -> ExitStatus {
        let deadline = Instant::now() + bound;
        loop {
            match self.child.try_wait().expect("try_wait on the supervisor") {
                Some(status) => {
                    self.exited = true;
                    return status;
                }
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "the supervisor is still running after {bound:?} — it must REFUSE a build that will not start, not loop"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    /// The captured stderr lines (the piped runs; empty when the
    /// supervisor ran with null stdio).
    fn stderr_text(&self) -> String {
        match &self.log {
            Some(log) => log.lock().unwrap().join("\n"),
            None => String::new(),
        }
    }

    /// Waits for the supervisor's next line containing `sub` (the
    /// `matches_seen`-th match skipped — the restart gate waits for the
    /// SECOND served line). The supervisor's own served confirmation is
    /// the test's deterministic gate: killing the serve child before
    /// the supervisor marked it served would land inside the
    /// start-check's probe window and read as a first-start death (the
    /// refusal) — the loaded-runner-safe order.
    fn wait_for_supervisor_line(
        &self,
        sub: &str,
        timeout: Duration,
        matches_seen: usize,
    ) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(log) = &self.log {
                let lines = log.lock().unwrap();
                let matches: Vec<&String> = lines.iter().filter(|l| l.contains(sub)).collect();
                if matches.len() > matches_seen {
                    return matches[matches_seen].clone();
                }
            }
            assert!(
                Instant::now() < deadline,
                "the supervisor did not say a line containing {sub:?} within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Like [`wait_ready`](SupervisorChild::wait_ready) but waits for a
    /// serve pid DIFFERENT from `old_pid` (the restart proof — the old
    /// child is dead, the supervisor started a new one).
    fn wait_ready_except(&mut self, old_pid: Option<u32>) -> Value {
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
                let payload: Value = serde_json::from_str(stdout.trim())
                    .unwrap_or_else(|e| panic!("the status answer is no JSON ({e}): {stdout}"));
                let pid = payload["pid"].as_u64().unwrap_or(0) as u32;
                if old_pid.is_none_or(|old| pid != old) {
                    return payload;
                }
            }
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    // The supervisor's own lines name the reason (the
                    // lean log — stderr).
                    let lines = self.stderr_text();
                    panic!(
                        "the supervisor died before the serve child became ready: {status} (data dir {})\nsupervisor lines:\n{lines}",
                        self.data_dir.display()
                    );
                }
                Ok(None) => {}
                Err(e) => panic!("watching the supervise child: {e}"),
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

impl Drop for SupervisorChild {
    fn drop(&mut self) {
        // A supervisor the test already reaped is NOT re-killed/re-waited
        // (the pid-reuse race — the E7S2 guard rule); the dirs are still
        // the guard's to remove.
        if !self.exited {
            // The GROUP kill (POSIX): the supervisor leads its process
            // group (pgid == its pid — the setsid detach), and the
            // serve child JOINED it — killing the supervisor ALONE
            // would orphan the child (it outlives the supervisor and
            // holds the data dir). `kill -KILL -<pgid>` takes the whole
            // group; the fallback (non-POSIX / a group that could not
            // be established) kills the supervisor alone — the child is
            // then the guard's only loose end (documented: a hard-killed
            // supervisor orphans its child by design — p4's shape).
            #[cfg(unix)]
            {
                // `kill -KILL -<pgid>` — the negative pid targets the
                // GROUP (two args: the signal, the negative pid).
                let _ = Command::new("kill")
                    .args(["-KILL", &format!("-{}", self.child.id())])
                    .status();
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.data_dir);
        let _ = std::fs::remove_dir_all(&self.agent_dir);
    }
}

/// Spawns `pi-rust supervise` in fresh dirs (the test-managed child —
/// the detach is the supervisor's own; `stderr` captures the
/// supervisor's lines when asked).
fn spawn_supervise(tag: &str, stderr: bool) -> SupervisorChild {
    let data_dir = temp_dir(tag);
    let agent_dir = temp_dir(&format!("{tag}-agent"));
    let mut cmd = Command::new(BIN);
    cmd.args(["supervise", "--data-dir"])
        .arg(&data_dir)
        .args(["--agent-dir"])
        .arg(&agent_dir)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null());
    if stderr {
        cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    supervise_child(cmd, data_dir, agent_dir, stderr)
}

/// The shared spawn: the caller's `Command` (stdio already set) + the
/// dirs; `capture_stderr` (the caller piped stderr) attaches the reader
/// thread that feeds `log` as the supervisor's lines arrive.
fn supervise_child(
    mut cmd: Command,
    data_dir: PathBuf,
    agent_dir: PathBuf,
    capture_stderr: bool,
) -> SupervisorChild {
    let mut child = cmd.spawn().expect("spawn pi-rust supervise");
    let log = if capture_stderr {
        let pipe = child.stderr.take().expect("the caller piped stderr");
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
        Some(log)
    } else {
        None
    };
    SupervisorChild {
        child,
        data_dir,
        agent_dir,
        exited: false,
        log,
    }
}

/// The serve pid named in a served line ("the server serves (pid N)").
fn served_line_pid(line: &str) -> u32 {
    let start = line
        .find("(pid ")
        .unwrap_or_else(|| panic!("the served line names the pid: {line}"))
        + "(pid ".len();
    let end = start
        + line[start..]
            .find(')')
            .unwrap_or_else(|| panic!("the served line closes the pid: {line}"));
    line[start..end]
        .parse()
        .unwrap_or_else(|e| panic!("the served line's pid is a number ({e}): {line}"))
}

/// The serve child's pid from a status payload.
fn serve_pid(payload: &Value) -> u32 {
    payload["pid"]
        .as_u64()
        .expect("the status payload carries the pid") as u32
}

/// `kill -<signal> <pid>` (the E7S2 e2e's signal path — the `kill`
/// binary, POSIX runners; the DASHED form is the one every `kill`
/// dialect accepts — the bare-name form is not portable).
fn kill_signal(signal: &str, pid: u32) -> bool {
    Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The hard kill by pid (the crash test's kill — cross-platform):
/// POSIX runs the `kill` binary (`kill_signal`); Windows runs
/// `taskkill /PID <pid> /F` (present in System32 on every Windows —
/// there is NO `kill.exe` there: Git for Windows ships `kill` as a
/// shell builtin, and even an MSYS2 `kill.exe` cannot signal a native
/// `pi-rust.exe` by pid — bug-review finding 2; an ungated `kill`
/// binary use fails the crash e2e deterministically on windows-latest).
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

/// Whether a pid is alive (`kill -0` — the E7S2 posture; a reaped pid
/// reads as gone).
fn pid_alive(pid: u32) -> bool {
    kill_signal("0", pid)
}

/// The process group a pid belongs to (`ps -o pgid= -p <pid>` — Linux +
/// macOS runners); `None` when `ps` is unavailable (the assertion then
/// skips — the group-kill proof is the graceful-shutdown test).
#[cfg(unix)]
fn process_group(pid: u32) -> Option<u32> {
    let out = Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    text.parse().ok()
}

/// The acceptance e2e: `supervise` spawns the serve child (status
/// answers), a HARD-KILLED serve child is RESTARTED by the supervisor
/// (the first backoff is 1 s — the restart arrives well inside the
/// budget), and the restarted server answers with a NEW pid. POSIX also
/// proves the process-group shape: the serve child JOINS the
/// supervisor's group (the supervisor leads it — the p4 shape).
///
/// The kill is gated on the SUPERVISOR's own served confirmation (its
/// "the server serves" line): the test's status poll can see the child
/// before the start-check's next probe does, and a kill inside that
/// window would read as a first-start death (the refusal) — the gate
/// makes the order deterministic on loaded runners (the supervisor's
/// served detection is itself part of what the e2e proves).
#[test]
fn e2e_supervise_starts_serve_and_restarts_after_crash() {
    // stderr captured (piped): the served gate + a startup refusal's
    // reason in the panic — the lean log stands in for the log file.
    let mut sup = spawn_supervise("crs", true);
    // The served gate (the supervisor's own confirmation — p4's
    // "listening" line's lean twin).
    let served1 = sup.wait_for_supervisor_line("the server serves (pid ", READY_TIMEOUT, 0);
    let first_pid = served_line_pid(&served1);
    // The end-to-end channel proof: `status` answers with the payload
    // field set, naming the SAME server the served line named.
    let payload = sup.wait_ready();
    let payload_pid = serve_pid(&payload);
    assert_eq!(
        payload_pid, first_pid,
        "the status payload and the served line name the same server"
    );
    assert!(payload["version"].is_string(), "the payload: {payload}");
    // The process-group shape (POSIX): the supervisor leads its group
    // (its pid IS the pgid — the setsid detach), and the serve child
    // JOINED it (the same pgid — the child was spawned without a new
    // group). `ps` proves it on the runners; the skip is honest where
    // `ps` is unavailable.
    #[cfg(unix)]
    {
        let sup_group = process_group(sup.pid());
        let child_group = process_group(first_pid);
        if let (Some(sg), Some(cg)) = (sup_group, child_group) {
            assert_eq!(
                sg,
                sup.pid(),
                "the supervisor leads its process group (pgid == its pid)"
            );
            assert_eq!(cg, sg, "the serve child joined the supervisor's group");
        }
    }
    // Hard-kill the serve child (no handlers run — the crash path; the
    // supervisor owns it, the test never holds its handle — the kill is
    // portable: `kill -KILL` on POSIX, `taskkill /F` on Windows).
    assert!(
        hard_kill_pid(first_pid),
        "the hard kill reached the serve child"
    );
    // The restart, confirmed by the supervisor itself: the SECOND served
    // line (the first backoff is 1 s; the budget is the loaded-runner
    // posture) — and the restarted server answers with a NEW pid.
    let served2 = sup.wait_for_supervisor_line("the server serves (pid ", READY_TIMEOUT, 1);
    let second_pid = served_line_pid(&served2);
    assert_ne!(
        second_pid, first_pid,
        "the restarted server is a NEW process"
    );
    let payload2 = sup.wait_ready();
    assert_eq!(serve_pid(&payload2), second_pid);
    assert!(
        payload2["uptime_s"].as_f64().unwrap_or(0.0) < 30.0,
        "the restarted server is fresh: {payload2}"
    );
    // The graceful stop (POSIX — Windows has no SIGTERM; the guard
    // stops the supervisor there): SIGTERM to the SUPERVISOR ends it
    // clean (0) and kills the serve child's group.
    #[cfg(unix)]
    {
        assert!(
            kill_signal("TERM", sup.pid()),
            "kill -TERM reached the supervisor"
        );
        let status = sup.reap();
        assert!(
            status.success(),
            "the graceful shutdown exits clean (got {status})"
        );
        // The serve child is GONE (the group kill took it — its pid is
        // reaped by the supervisor before it exits).
        let deadline = Instant::now() + Duration::from_secs(10);
        while pid_alive(second_pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !pid_alive(second_pid),
            "the graceful shutdown killed the serve child's process group (pid {second_pid} lives)"
        );
        // The channel lock is released (serve's graceful path — the
        // socket file is gone; the E7S1 stale path is the backstop).
        assert!(
            !socket_path(&sup.data_dir).exists(),
            "the graceful shutdown released the lock (the socket file is gone)"
        );
        // `status` reads as "not running" (the NobodyHeld path).
        let out = Command::new(BIN)
            .args(["status", "--data-dir"])
            .arg(&sup.data_dir)
            .env_remove("PI_CODING_AGENT_DIR")
            .output()
            .expect("spawn pi-rust status");
        assert!(!out.status.success(), "no server answers any more");
    }
}

/// The start-check refusal: a build that will NOT start (the data dir
/// is an existing FILE — the E7S1 take cannot work on it) is REFUSED —
/// since E7S5 the supervisor's OWN pid phase refuses it (the data dir
/// cannot be created → the start-check wording, exit 1) BEFORE any
/// spawn; pre-E7S5 the serve child's take failed and the supervisor
/// ended with the child's code (the exit code, the wording and the
/// bound are unchanged — p4: "the supervisor ends with its exit code").
/// It does NOT loop (the refusal bound fails the test if it ever
/// retried — a retry loop would take ~31 s, p4's TRIES schedule).
#[test]
fn e2e_start_check_refuses_a_build_that_will_not_start() {
    // The data dir is a FILE (the E7S1 take cannot work on it: the dir
    // creation / socket bind fails — since E7S5 the supervisor's pid
    // phase refuses it before spawning; the child would exit 1 either
    // way).
    let data_dir = std::env::temp_dir().join(format!(
        "pi-e7s3-e2e-broken-{}-file",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::write(&data_dir, b"not a directory").unwrap();
    let agent_dir = temp_dir("refusal-agent");
    let mut cmd = Command::new(BIN);
    cmd.args(["supervise", "--data-dir"])
        .arg(&data_dir)
        .args(["--agent-dir"])
        .arg(&agent_dir)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut sup = supervise_child(cmd, data_dir.clone(), agent_dir.clone(), true);
    // The supervisor must END (refuse) — within the bound (a broken
    // build is not retried: the first-start refusal ends with the
    // child's code).
    let status = sup.wait_exit_bounded(REFUSAL_TIMEOUT);
    let stderr_text = sup.stderr_text();
    assert!(
        !status.success(),
        "the refusal exits non-zero (the start-check)"
    );
    assert_eq!(
        status.code(),
        Some(1),
        "the supervisor ends with the child's exit code (p4 parity)"
    );
    // The refusal names it (the supervisor's line — the lean log).
    assert!(
        stderr_text.contains("refusing"),
        "the refusal names it: {stderr_text}"
    );
    // The bound: the refusal was immediate (the child died in
    // milliseconds — a retry loop would take ~31 s; the bound above
    // already fails a looper, this names the p4 shape).
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the refusal was immediate (elapsed {:?})",
        started.elapsed()
    );
    let _ = std::fs::remove_file(&data_dir);
    // The Drop guard removes the dirs (the supervisor is reaped — no
    // re-kill).
}

/// The start-check Died path RESTORED (the bug-review Q3): a serve
/// child that DIES BEFORE SERVING ends the supervision with the
/// child's exit code — a REGULAR FILE at `<data-dir>/server.sock` (the
/// data dir is fine — the supervisor's E7S5 pid phase passes; the
/// serve child's E7S1 probe bails "is not a socket"). Since E7S5 the
/// S-02 refusal lands at the supervisor's OWN pid phase (the broken
/// dir refused BEFORE any spawn), so the start_check → Died →
/// Action::End(code) → exit wiring lost its e2e — this restores it.
/// POSIX-only: the Windows channel is a named pipe whose name is a
/// hash of the socket path — a file at the path is inert there (the
/// child would serve over the pipe; the `ensure_agent_dir` test's own
/// comment records the divergence).
#[test]
#[cfg(unix)]
fn e2e_a_child_that_dies_before_serving_ends_with_the_child_code() {
    let data_dir = temp_dir("died");
    // The regular file at the socket path (the E7S1 probe: "is not a
    // socket; remove it if no pi-rust server runs there").
    std::fs::write(socket_path(&data_dir), b"not a socket").unwrap();
    let agent_dir = temp_dir("died-agent");
    let mut cmd = Command::new(BIN);
    cmd.args(["supervise", "--data-dir"])
        .arg(&data_dir)
        .args(["--agent-dir"])
        .arg(&agent_dir)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut sup = supervise_child(cmd, data_dir.clone(), agent_dir.clone(), true);
    // The supervisor must END (refuse) — within the bound (the first
    // start dies in milliseconds; the p4 shape ends with the child's
    // code — a retry loop would take ~31 s and fails the bound).
    let status = sup.wait_exit_bounded(REFUSAL_TIMEOUT);
    assert!(
        !status.success(),
        "the refusal exits non-zero (the start-check): {status}"
    );
    assert_eq!(
        status.code(),
        Some(1),
        "the supervisor ends with the child's exit code (p4 parity)"
    );
    // The refusal names it: the supervisor's OWN line (the "refusing"
    // wording — the first-start death) AND the child's reason on the
    // inherited stderr ("is not a socket" — the probe's bail: the child
    // died at the take for exactly this reason).
    let stderr_text = sup.stderr_text();
    assert!(
        stderr_text.contains("refusing"),
        "the refusal names it: {stderr_text}"
    );
    assert!(
        stderr_text.contains("is not a socket"),
        "the child's own reason is on the inherited stderr: {stderr_text}"
    );
    // The bound: the refusal was immediate (the child died in
    // milliseconds — no TRIES loop: a FIRST start that dies before
    // serving is the refusal, not a retry).
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the refusal was immediate (elapsed {:?})",
        started.elapsed()
    );
    // The Drop guard removes the dirs (the supervisor is reaped — no
    // re-kill; the "not a socket" file goes with the data dir).
}

/// The duplicate-supervisor regression (bug-review finding 1): a SECOND
/// `supervise` on the SAME data dir must be REFUSED, not looped. Since
/// E7S5 the refusal is STRONGER and lands EARLIER: the supervisor
/// claims `<data-dir>/supervisor.pid` at startup (the E7S5 contract) —
/// a LIVE recorded pid refuses before any spawn (exit 1, "another
/// supervisor already runs … refusing to start a second one"), so two
/// supervisors never coexist and the loop path is unreachable through
/// this scenario. The original bug (pre-E7S5): child #2 exited 1 (the
/// channel held — the serve path's "another pi-rust server already runs
/// … refusing" line), but the start-check probed the SAME `server.sock`
/// — child #1's server answered it; that answer (child #1's OWN pid)
/// read as child #2's served state → a misread served crash → the
/// crash path's endless respawn loop (the bound below fails the test at
/// ~15 s). The pid-match hardening fixed that reading; the E7S5 pid
/// file refuses the second supervisor at the door. The pid-match logic
/// itself stays pinned by the unit test
/// (`a_ping_answer_counts_as_served_only_when_it_echoes_the_child_pid`).
/// The discriminators here: supervisor #2's stderr must NOT contain a
/// served line ("the server serves" — the misread's signature) and MUST
/// contain the pid-file refusal wording ("already runs" — NOT bare
/// "refusing", which child #2's inherited "already runs … refusing"
/// serve line would also satisfy).
#[test]
fn e2e_a_second_supervisor_on_the_same_data_dir_is_refused_not_looping() {
    // Supervisor #1: served + ready — its serve child holds the channel.
    let mut sup1 = spawn_supervise("dupe", true);
    let served1 = sup1.wait_for_supervisor_line("the server serves (pid ", READY_TIMEOUT, 0);
    let first_pid = served_line_pid(&served1);
    let payload = sup1.wait_ready();
    assert_eq!(serve_pid(&payload), first_pid);
    // Supervisor #2 on the SAME data dir (a fresh agent dir — only the
    // channel is shared), its stderr piped (the assertions read it).
    let data_dir = sup1.data_dir.clone();
    let agent_dir = temp_dir("dupe-agent");
    let mut cmd = Command::new(BIN);
    cmd.args(["supervise", "--data-dir"])
        .arg(&data_dir)
        .args(["--agent-dir"])
        .arg(&agent_dir)
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut sup2 = supervise_child(cmd, data_dir.clone(), agent_dir.clone(), true);
    // The refusal bound: pre-fix the misread loop respawns forever
    // (1, 2, 4, 8, 16 s …) — the bound fails the test at ~15 s with the
    // "must REFUSE … not loop" assertion (a proper regression test).
    let status = sup2.wait_exit_bounded(REFUSAL_TIMEOUT);
    let stderr_text = sup2.stderr_text();
    assert!(
        !status.success(),
        "the second supervisor exits non-zero (the refusal): {status}"
    );
    // The discriminator (the misread's signature): NO served line —
    // child #1's ping answer must not read as child #2's served state.
    assert!(
        !stderr_text.contains("the server serves"),
        "the misread served line must not appear: {stderr_text}"
    );
    // The supervisor's OWN refusal wording (the E7S5 pid-file claim —
    // NOT bare "refusing": child #2's inherited "already runs …
    // refusing" serve line would satisfy a bare check, and the refusal
    // now lands before any spawn — no served line is possible).
    assert!(
        stderr_text.contains("already runs"),
        "the second supervisor names its own refusal: {stderr_text}"
    );
    // Supervisor #1 still serves — the SAME pid (the hardening never
    // disturbs the single-supervisor case: the channel IS the child's
    // lock, so its answer's pid matches by construction).
    let payload = sup1.wait_ready();
    assert_eq!(
        serve_pid(&payload),
        first_pid,
        "supervisor #1's serve child is untouched (same pid)"
    );
    // POSIX: TERM + reap supervisor #1 IN THE TEST BODY — before any
    // Drop. The LIFO guard order: sup2's guard (declared later) fires
    // FIRST and owns the SHARED data dir (it remove_dir_all's it) —
    // supervisor #1 must already be gone when that runs. Windows: the
    // guards handle it (the supervisor is killed alone — the orphaned
    // serve child is the documented residual).
    #[cfg(unix)]
    {
        assert!(
            kill_signal("TERM", sup1.pid()),
            "kill -TERM reached supervisor #1"
        );
        let status = sup1.reap();
        assert!(
            status.success(),
            "the graceful shutdown exits clean (got {status})"
        );
    }
}

/// The help path: `supervise --help` prints the usage and exits 0 (the
/// E7S2 subcommands' shape — no side effects, no detach).
#[test]
fn e2e_supervise_help_is_clean() {
    let out = Command::new(BIN)
        .args(["supervise", "--help"])
        .output()
        .expect("spawn pi-rust supervise --help");
    assert!(out.status.success(), "--help exits 0");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        stdout.contains("Usage: pi-rust supervise"),
        "the usage line: {stdout}"
    );
    assert!(stdout.contains("--data-dir"), "the options: {stdout}");
}

/// The channel is usable under supervision: the `ping` round-trip over
/// the E7S1 channel while the supervisor runs (the library client —
/// the E7S2 e2e's direct-drive pattern; the start-check itself rides
/// this exact path).
#[test]
fn e2e_ping_answers_under_supervision() {
    let mut sup = spawn_supervise("ping", false);
    let payload = sup.wait_ready();
    let pid = serve_pid(&payload);
    match exchange(
        &socket_path(&sup.data_dir),
        &Request::new("ping", json!({})),
        Duration::from_secs(10),
    )
    .unwrap()
    {
        Exchange::Answered(r) => {
            assert!(r.success, "the ping answers: {r:?}");
            assert_eq!(
                r.data,
                Some(json!({"pong": true, "pid": pid})),
                "the ping echoes the serve child's pid"
            );
        }
        other => panic!("expected an answer, got {other:?}"),
    }
    #[cfg(unix)]
    {
        assert!(
            kill_signal("TERM", sup.pid()),
            "kill -TERM reached the supervisor"
        );
        let _ = sup.reap();
    }
}
