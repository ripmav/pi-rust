//! E7S3 — `pi-rust supervise`: the detached supervisor (p4 server
//! architecture, [ADR 0008](../docs/adr/0008-p4-server-architecture.md)
//! D24 lean rust-native equivalent, Epic E7 in `docs/epics.md`).
//!
//! **What it is:** the process that makes the E7S2 server daemon
//! ([`crate::server_cli`] `serve`) self-healing — the p4 `supervisor.ts`
//! role, as a lean rust-native equivalent (D24), NOT a 1:1 port. It
//! spawns the `serve` daemon as a child (the SAME binary, `serve`
//! subcommand — the supervisor does NOT hold the store or the channel;
//! the child does, D29/D28), leads its process group, monitors the
//! child, restarts it after a crash with exponential backoff, refuses a
//! build that will not start, and shuts the whole group down cleanly.
//! The supervisor WRAPS `serve` — it does not modify it (E7S2 is
//! settled).
//!
//! **Launch (D30 — open, assumed until decided):** `pi-rust supervise`
//! is the spawnable entry (the story's e2e "crash → restart" needs one);
//! the user-facing control CLI ([`crate::server_control`]) wraps it since
//! E7S5. D29 (open): `serve` itself stays FOREGROUND — the
//! backgrounding/detaching lives HERE.
//!
//! **E7S5 — the pid file + the stop mechanism (the control contract):**
//! `start` spawns this process and needs to find it again to stop it;
//! the channel alone is not enough (a crash-looping child leaves the
//! socket silent — the stop must still work, D-2). The supervisor
//! therefore writes `<data-dir>/supervisor.pid` (create_new; a recorded
//! pid that is no longer alive — or unparseable — is replaced, the
//! stale-pid cleanup; a LIVE recorded pid is a refusal: a second
//! supervisor on the same data dir exits 1 naming it, so two never
//! coexist — the pid file's lean stand-in for p4's `supervisor.sock`,
//! D-3 forbids the second socket) and removes it on exit (own-pid
//! guard). `stop` reads the pid file and stops this process
//! GRACEFULLY: POSIX sends SIGTERM (the E7S3 signal path — the watcher
//! kills the child's process group); Windows writes
//! `<data-dir>/stop.request`, which a poller thread (every
//! [`STOP_POLL`]) consumes — a detached Windows supervisor's console is
//! not reliably reachable from another process, and the file works
//! while the serve child crash-loops (the poller is independent of the
//! child's state). The poller runs on EVERY platform (the POSIX path is
//! the safety net + the cross-platform e2e coverage of the Windows
//! mechanism); a stop request found at startup is cleared AFTER a
//! successful pid claim (it targeted the supervisor that owned the dir
//! when it was written — and a REFUSED second supervisor must not clear
//! the LIVE first one's ask, the review Q1). The pid file
//! lives in the private (0700) data dir — the trust is the OS user (the
//! E7S1 model, no token). The pid-reuse limit (a recorded pid reused by
//! an unrelated process reads as live) is documented in
//! `crate::server_control`.
//!
//! **Stdio (the spawner's choice, E7S5):** `start` spawns this process
//! with stdin/stdout null and stderr INHERITED — the supervised chain
//! must outlive its spawner, so its stderr is never a pipe owned by
//! `start` (a closed pipe would fail every later lifecycle write —
//! `eprintln!` panics on a write error — and take the server down);
//! the inherited stderr is the user's terminal or a file (the p4
//! log-file layout is a follow-up — the server log is out of E7, per
//! `layout`'s module docs). The inherited stderr still
//! dies with its TERMINAL (bug-review r1 finding 3): POSIX `setsid`
//! shields the chain from SIGHUP, but once the spawning tty is gone the
//! inherited fd fails writes with EIO — an idle server survives
//! (nothing writes), the next lifecycle/log write panics and takes the
//! chain down (a graceful `stop` still succeeds — its file ops never
//! touch stderr). Redirect stderr to a file until the log layout lands.
//!
//! **Detachment + process group (POSIX):** on startup the supervisor
//! calls `setsid(2)` — it becomes its own session leader and thus leads
//! a process group (`getpgid(0) == getpid()`); the `serve` child is
//! spawned WITHOUT a new session/group, so it JOINS the supervisor's
//! group (the p4 shape: "it leads a process group its server joins").
//! If `setsid` fails with EPERM (the process already IS a group leader —
//! e.g. an interactive shell with job control spawned it), the
//! supervisor is its own group leader anyway and carries on. A group
//! that could NOT be established (exotic `setsid` failures) is detected
//! up front and the shutdown degrades to signalling the child pid
//! directly — never a group that might contain foreign processes.
//!
//! **Windows (lean equivalent — documented deviation):** Windows has no
//! `setsid`/process groups in the std surface. The supervisor stays a
//! plain process (the spawner's stdio, no re-exec); console ctrl-c
//! reaches BOTH the supervisor and the `serve` child (the child traps it
//! — the E7S2 graceful path), so a foreground stop works; a detached
//! Windows stop is "kill the supervisor" (the kernel frees the pipe's
//! name at child exit — the E7S1 path). Whole-tree kills would need
//! Windows job objects (`windows-sys` `Win32_System_JobObjects`) — a
//! flagged follow-up (E7S5/E7S6 hardening), NOT a new dependency here.
//!
//! **The restart schedule (the story's contract):** a `serve` child that
//! ran healthy and then CRASHED is started again after 1 s, doubled for
//! each crash in a row — 1, 2, 4, 8, 16 s — capped at 16 s; a run that
//! lasted at least [`SETTLED_RUN`] (60 s — p4's `SETTLED_MS`) was no
//! crash in a row and RESETS the schedule to 1 s (p4 parity). The
//! schedule computation ([`Backoff`], [`retry_wait`]) is pure and
//! unit-tested; the e2e proves ONE cycle (the first backoff is 1 s —
//! deterministic on loaded CI runners).
//!
//! **`RESTART_EXIT` (p4 parity — `supervisor.ts` reads it from
//! `files.ts`, value 75, `RESTART_EXIT = 75` at `files.ts:515`):** a
//! server that exits with [`RESTART_EXIT`] asks to be started AGAIN AT
//! ONCE (no wait — the backoff resets; p4 `Starts.next`: the RESTART_EXIT
//! check comes FIRST, even before the served check). Exit 0 is a clean
//! stop — the supervisor ends with it. Any OTHER exit after serving is a
//! crash (backoff restart). Lean deviation: nothing in E7S2's `serve`
//! produces 75 yet (the restart command surface is E7S5); the mapping is
//! implemented + unit-tested now and activates when a producer lands —
//! the supervisor does not modify `serve` to emit it.
//!
//! **Start-check (refuses a build that will not start):** p4's
//! `start-check.ts` refuses a checkout that would not start before
//! restarting it. The lean rust-native equivalent needs NO child-side
//! protocol and NO modification of `serve`: right after a spawn the
//! supervisor POLLS the E7S1 channel itself — a `ping` exchange against
//! the data dir's `server.sock` ([`crate::server::exchange`]). A `ping`
//! answer = the child SERVED (its store open, its channel bound — p4's
//! "listening"), and the supervisor says so (`the server serves (pid
//! N)` — the line the e2e gates its crash kill on, so the kill can
//! never land inside the probe window and read as a first-start death).
//! The served state is the CHILD's by identity: a ping answer counts
//! only when it echoes the child's pid ([`answer_is_own_served`]) — a
//! neighbour's answer on the same data dir (a second supervisor, a held
//! channel) is nobody's served, so the child's death then reads as the
//! first-start refusal, not a crash loop (p4's named "another server on
//! the directory" case; supervisor.ts:9-10).
//! A child that DIES before serving: on the FIRST start
//! the supervisor REFUSES and ends with the child's exit code (p4: "the
//! supervisor ends with its exit code instead of trying again for
//! ever" — a busy port, a held lock, a broken data dir); on a RESTART
//! (an earlier start served) it retries the same schedule — 1, 2, 4, 8,
//! 16 s, [`FAILED_START_TRIES`] = 5 tries (p4's `TRIES` — "a lock or a
//! port the old process still releases") — then gives up. A child alive
//! but silent past [`START_CHECK_TIMEOUT`] is refused too (killed, exit
//! 1). The natural e2e refusal path: a data dir that cannot work (an
//! existing FILE — the E7S1 take fails, the child exits).
//!
//! **Shutdown:** SIGINT/SIGTERM (POSIX) / console ctrl-c (Windows) →
//! the supervisor kills the CHILD'S PROCESS GROUP (POSIX — SIGTERM to
//! `-pgid`; the group includes the supervisor itself, harmless: the live
//! tokio handler catches the self-directed signal), waits
//! [`SHUTDOWN_GRACE`], escalates SIGKILL to the child pid (NOT the group
//! — SIGKILL to the group would kill the supervisor before it can reap
//! and report), and exits 0. `serve`'s own graceful path (E7S2) releases
//! the channel lock on SIGTERM; a hard-killed child's stale socket file
//! is cleaned by the next take (the E7S1 path — the backstop).
//!
//! **Stdlib-first / no new dependencies:** the POSIX bits are raw ABI
//! declarations (`setsid`, `getpgid`, `kill` — `extern "C"`, no `libc`
//! crate) + `std::os::unix::process::CommandExt` where needed; signal
//! numbers (SIGTERM 15, SIGKILL 9, ESRCH 3) are identical across the
//! Linux/macOS/BSD targets this builds for — documented at the
//! declaration. Everything else is std + the existing tokio (the
//! `signal` feature the E7S2 daemon already uses).
//!
//! **Logging (lean deviation):** p4 writes the server log + supervisor
//! lines to `logs/server.log` in the state dir and keeps a `start.json`
//! failure record; the lean equivalent prints supervisor lines to stderr
//! (the spawner captures them — the lifecycle lines: `the server starts
//! (pid N)`, `the server serves (pid N)`, the restart/refusal reasons)
//! and lets `serve`'s own corelog stand.
//! The log-file layout + the start-failure state file are follow-ups
//! (E7S5/E7S6) — the refusal still names its reason (stderr + the exit
//! code).
//!
//! **Data dir (E7S6 — canonical):** `--data-dir` or the layout's DATA
//! kind ([`crate::server::layout`] — the platform data root/pi-rust; the
//! E7S1 provisional resolution it replaced never shipped) — the same
//! resolution as `serve`/`status` (the start-check probes that dir's
//! `server.sock`; an over-long socket path binds through the E7S6 short
//! link). The e2e drives `--data-dir` (a managed run never touches the
//! real home dir).
//!
//! **Out of this story (per the epic):** the control CLI
//! `start/stop/restart/list/paths` (E7S5 — landed in
//! [`crate::server_control`]; `supervise` stays the spawnable mechanism,
//! the pid file + the stop-request poller are its contract with the
//! control CLI), session/worker spawning + IPC
//! (E7S4), the file-layout rework (E7S6), the session-store bridge
//! (E7S7), the Windows job-object group kill (documented above), and any
//! change to `serve`/`status` (E7S2 — settled; the supervisor wraps).

use anyhow::{bail, Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::server::{exchange, socket_path, Exchange, Response};

/// A server ending with this exit code asked to be started again AT ONCE
/// (p4 parity — `RESTART_EXIT = 75` in the upstream `files.ts`, line
/// 515; `supervisor.ts` reads it at its `Starts.next`). Nothing in
/// E7S2's `serve` produces it yet (the restart surface is E7S5) — the
/// mapping is implemented now so a producer activates it without a
/// supervisor change.
pub const RESTART_EXIT: i32 = 75;

/// The first restart wait: 1 s, doubled for each crash in a row (the
/// story's 1/2/4/8/16 schedule; p4's `FIRST_DELAY_MS`).
const FIRST_BACKOFF: Duration = Duration::from_secs(1);

/// The backoff cap: 16 s (the story's schedule tail — p4 caps the crash
/// backoff at 30 s, `LONGEST_DELAY_MS`; the story row names 1/2/4/8/16
/// and the cap is 16 s — documented lean deviation).
const MAX_BACKOFF: Duration = Duration::from_secs(16);

/// A run this long was no crash in a row: the next wait is the first one
/// again (p4's `SETTLED_MS` = 60 s).
const SETTLED_RUN: Duration = Duration::from_secs(60);

/// How often a start that died BEFORE serving is retried once an earlier
/// start served: 1, 2, 4, 8 and 16 s apart (p4's `TRIES` = 5 — the same
/// numbers as the crash schedule), then the supervisor gives up.
const FAILED_START_TRIES: usize = 5;

/// How long a start gets to SERVE (answer a `ping` on the channel)
/// before the supervisor refuses it — the same loaded-runner budget as
/// the E7S2 e2e ready-wait (a cold start is a process spawn + the
/// channel bind: milliseconds; the budget is for loaded CI runners).
const START_CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// The gap between start-check probes (the channel poll).
const START_CHECK_POLL: Duration = Duration::from_millis(150);

/// One `ping` probe's deadline (a holder either answers or is not there;
/// a silent holder is exotic — the poll loop keeps going either way).
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The grace a child gets to end gracefully (release its lock) before
/// the SIGKILL escalation.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// The supervisor's pid-file name inside the data dir (the E7S5 control
/// contract — [`claim_supervisor_pid_file`]/[`remove_supervisor_pid_file`]):
/// `start`/`stop` find the supervisor through it; the file lives in the
/// private (0700) data dir (the trust is the OS user — no token).
pub const SUPERVISOR_PID_NAME: &str = "supervisor.pid";

/// The stop-request file name inside the data dir (the E7S5 Windows stop
/// mechanism — a detached supervisor's console is not reachable from
/// another process; the poller thread consumes the file, see the module
/// docs).
pub const STOP_REQUEST_NAME: &str = "stop.request";

/// The stop-request poll cycle (the E7S5 Windows stop mechanism; mirrors
/// the worker sweeper's cycle — a stop request is answered within one
/// cycle).
const STOP_POLL: Duration = Duration::from_millis(250);

/// SIGTERM — 15 on Linux, macOS and the BSDs (the targets this builds
/// for); raw ABI, no `libc` crate (the stdlib-first rule).
#[cfg(unix)]
const SIGTERM: std::os::raw::c_int = 15;

/// SIGKILL — 9 on every POSIX target.
#[cfg(unix)]
const SIGKILL: std::os::raw::c_int = 9;

// The POSIX process-group surface: raw ABI declarations (the
// stdlib-first rule — `libc`/`nix` are NOT dependencies; these are the
// three calls the lean detach/group-kill needs, stable across the
// Linux/macOS/BSD targets). `setsid` makes the caller a new session +
// process-group leader; `getpgid(0)` reads the caller's group; `kill`
// signals a pid (negative = the process group) — signal 0 is the
// liveness probe.
#[cfg(unix)]
extern "C" {
    fn setsid() -> std::os::raw::c_int;
    fn getpgid(pid: std::os::raw::c_int) -> std::os::raw::c_int;
    fn kill(pid: std::os::raw::c_int, sig: std::os::raw::c_int) -> std::os::raw::c_int;
}

// ── the restart schedule (pure — unit-tested) ───────────────────────────

/// The crash-backoff state the supervisor keeps across its starts (p4's
/// `Starts`, lean): the current wait, doubling up to [`MAX_BACKOFF`],
/// reset after a [`SETTLED_RUN`]-long run.
#[derive(Debug)]
pub struct Backoff {
    delay: Duration,
}

impl Backoff {
    /// A fresh schedule: the first wait is [`FIRST_BACKOFF`].
    pub fn new() -> Self {
        Backoff {
            delay: FIRST_BACKOFF,
        }
    }

    /// Reset to the first wait (a restart ask or a settled run).
    pub fn reset(&mut self) {
        self.delay = FIRST_BACKOFF;
    }

    /// The wait to apply now, then double it (capped at [`MAX_BACKOFF`]).
    pub fn next(&mut self) -> Duration {
        let wait = self.delay;
        self.delay = std::cmp::min(wait * 2, MAX_BACKOFF);
        wait
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff::new()
    }
}

/// The wait before the `tries`-th retry of a start that died before
/// serving (p4's `TRIES` schedule: 1, 2, 4, 8, 16 s —
/// `FIRST_BACKOFF * 2^(tries-1)`, capped at [`MAX_BACKOFF`]).
fn retry_wait(tries: usize) -> Duration {
    let multiplier = 2u32.saturating_pow(tries.saturating_sub(1) as u32);
    std::cmp::min(FIRST_BACKOFF * multiplier, MAX_BACKOFF)
}

/// How one `serve` start ended (p4's `Ended`, lean): the exit code (1
/// for a signal death — p4's `exit ?? 1`), whether the child SERVED
/// (answered a `ping` on the channel), and how long it ran.
#[derive(Debug, Clone)]
pub struct Ended {
    /// The child's exit code (1 when it died on a signal).
    pub code: i32,
    /// Whether the child served before it ended.
    pub served: bool,
    /// How long the child ran (the settled-run test).
    pub ran: Duration,
    /// The p4 `exit N` / `signal S` wording for the log line (a signal
    /// death reports its name, not a code — the lean parity of p4's
    /// `ended.signal === null ? ... : ...`).
    pub how: String,
}

/// What follows a start (p4's `Next`, lean): end the supervision, start
/// again at once, or wait and start again (with the line the log says).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// End the supervision with this exit code (p4: the child's code —
    /// "the supervisor ends with its exit code").
    End(i32),
    /// Start again at once (a [`RESTART_EXIT`] ask; the backoff resets).
    RestartNow,
    /// Start again after this wait (the log line names the reason).
    Wait(Duration, String),
}

/// The decision state across starts (p4's `Starts`, lean): the crash
/// backoff, whether ANY start served yet, and the failed starts since
/// the last one that did.
#[derive(Debug)]
pub struct Starts {
    backoff: Backoff,
    served: bool,
    failed: usize,
}

impl Starts {
    /// Fresh state: nothing served yet, the first wait ahead.
    pub fn new() -> Self {
        Starts {
            backoff: Backoff::new(),
            served: false,
            failed: 0,
        }
    }

    /// What follows the start that ended as `ended` after running
    /// `ran` (the p4 `Starts.next` order: the RESTART_EXIT ask FIRST,
    /// then the clean stop / first-start refusal, then the crash
    /// backoff, then the failed-restart retries).
    pub fn next(&mut self, ended: &Ended) -> Action {
        if ended.served {
            self.served = true;
            self.failed = 0;
        }
        // Asked for (`RESTART_EXIT`, p4 parity): started again at once,
        // the backoff reset — checked FIRST (p4 checks it before the
        // served tests; even a start that never served may ask it).
        if ended.code == RESTART_EXIT {
            self.backoff.reset();
            return Action::RestartNow;
        }
        // A stop (exit 0), or a first start that died before serving:
        // the refusal — end with the child's code (the start-check).
        if ended.code == 0 || (!ended.served && !self.served) {
            return Action::End(ended.code);
        }
        if ended.served {
            // A crash after serving: the settled run resets the
            // schedule (p4's `SETTLED_MS` rule), then the wait doubles.
            if ended.ran >= SETTLED_RUN {
                self.backoff.reset();
            }
            let wait = self.backoff.next();
            return Action::Wait(
                wait,
                format!(
                    "the server exited with {}; starting it again in {} s",
                    ended.code,
                    wait.as_secs()
                ),
            );
        }
        // A restart that died before serving (a lock or a port the old
        // process still releases — p4's `TRIES`): retry, then give up.
        self.failed += 1;
        if self.failed > FAILED_START_TRIES {
            return Action::End(ended.code);
        }
        let wait = retry_wait(self.failed);
        Action::Wait(
            wait,
            format!(
                "the server died before it served ({}); starting it again in {} s ({} of {})",
                ended.how,
                wait.as_secs(),
                self.failed,
                FAILED_START_TRIES
            ),
        )
    }
}

/// The give-up line after the failed-start retries (p4's end-why —
/// `supervisor.ts:206`: "the server died before it served N times in a
/// row; giving up"; N = the failed count at give-up — p4's `tries` =
/// TRIES + 1, the same as here). The `Died` arm prints THIS instead of
/// the first-start refusal wording: a give-up is a restart that never
/// came back, not a first start that will not start.
fn give_up_line(failed: usize) -> String {
    format!("the server died before it served {failed} times in a row; giving up")
}

/// The p4 `exit N` / `signal S` wording for one start's end (the log
/// line's tail — a signal death names the signal, not a code).
fn ended_how(status: &ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit {code}"),
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                match status.signal() {
                    Some(sig) => format!("signal {sig}"),
                    None => "exit unknown".to_string(),
                }
            }
            #[cfg(not(unix))]
            {
                "signal".to_string()
            }
        }
    }
}

impl Default for Starts {
    fn default() -> Self {
        Starts::new()
    }
}

// ── the arguments ────────────────────────────────────────────────────────

const SUPERVISE_HELP: &str = "\
Usage: pi-rust supervise [options]

Run the pi-rust server under the E7S3 supervisor: detaches (POSIX
setsid), leads a process group the serve child joins, spawns `serve`
(the same binary — the child holds the store + the channel), restarts
it after a crash with exponential backoff (1/2/4/8/16 s, capped; reset
after a healthy run), and REFUSES a build that will not start (exit
code: the child's). A server exiting RESTART_EXIT (75) is started again
at once. Stop the supervisor with SIGINT/SIGTERM (POSIX) — it kills the
child's process group; the control CLI (pi-rust start/stop/restart)
drives it (E7S5). The pid file <data-dir>/supervisor.pid names this
process to the control CLI; a live recorded pid refuses a second
supervisor. Windows's cross-process stop is a stop.request file in the
data dir (the poller consumes it).

Options:
  --data-dir <dir>     the private data dir holding server.sock (default:
                       the canonical data dir — the platform data root/pi-rust,
                       E7S6; the start-check probes its channel)
  --agent-dir <dir>    the agent dir passed to the serve child
  --session-dir <dir>  session-store override passed to the serve child
  --help, -h           show this help";

/// The parsed `supervise` arguments (the `serve` options, passed
/// through to the child).
#[derive(Debug, Default)]
struct SuperviseArgs {
    data_dir: Option<PathBuf>,
    agent_dir: Option<PathBuf>,
    session_dir: Option<String>,
}

fn parse_supervise_args(args: &[String]) -> Result<Option<SuperviseArgs>> {
    let mut out = SuperviseArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--data-dir" => out.data_dir = Some(PathBuf::from(val(args, &mut i, "--data-dir")?)),
            "--agent-dir" => out.agent_dir = Some(PathBuf::from(val(args, &mut i, "--agent-dir")?)),
            "--session-dir" => out.session_dir = Some(val(args, &mut i, "--session-dir")?),
            other => bail!("supervise: unknown argument {other} (see pi-rust --help)"),
        }
        i += 1;
    }
    Ok(Some(out))
}

/// The `serve` child's arguments: the same binary's `serve` subcommand
/// with the parsed dirs passed through (the supervisor does NOT modify
/// `serve` — it wraps it; E7S2 settled).
fn serve_child_args(parsed: &SuperviseArgs) -> Vec<String> {
    let mut args = vec!["serve".to_string()];
    if let Some(d) = &parsed.data_dir {
        args.push("--data-dir".to_string());
        args.push(d.display().to_string());
    }
    if let Some(a) = &parsed.agent_dir {
        args.push("--agent-dir".to_string());
        args.push(a.display().to_string());
    }
    if let Some(s) = &parsed.session_dir {
        args.push("--session-dir".to_string());
        args.push(s.clone());
    }
    args
}

/// The value of a `--flag <value>` argument (the next one — the
/// `server_cli` rule).
fn val(args: &[String], i: &mut usize, flag: &str) -> Result<String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .with_context(|| format!("missing value for {flag}"))
}

// ── the supervisor state (the shutdown handshake) ────────────────────────

/// What the signal path and the supervision loop share: the stopping
/// flag (set BEFORE any kill — the loop must never read a stop's child
/// death as a crash), the current child pid (the fallback target when
/// the group is not led), and whether the supervisor leads its process
/// group (the group-kill safety gate — computed once at startup).
struct SupervisorState {
    stopping: AtomicBool,
    // The current child pid — the POSIX fallback target AND the Windows
    // stop-request path's termination target (the poller kills the child
    // by pid: a detached Windows child has no console to ctrl-c).
    child_pid: AtomicU32,
    #[cfg_attr(not(unix), allow(dead_code))] // the group-kill gate is POSIX-only
    group_leader: bool,
}

impl SupervisorState {
    fn new(group_leader: bool) -> Self {
        SupervisorState {
            stopping: AtomicBool::new(false),
            child_pid: AtomicU32::new(0),
            group_leader,
        }
    }

    /// The shutdown ask (the signal path): the flag FIRST (p4's order —
    /// "ready before the kill"), then SIGTERM to the child's process
    /// group (POSIX; the group includes the supervisor itself — harmless,
    /// the live tokio handler catches the self-directed signal), with
    /// the child pid as the fallback when the group is NOT led (never
    /// signal a group that might contain foreign processes), then the
    /// SIGKILL escalation thread (the child pid only — SIGKILL to the
    /// group would kill the supervisor before it can reap).
    fn stop(&self) {
        if self.stopping.swap(true, Relaxed) {
            return; // a second signal changes nothing
        }
        #[cfg(unix)]
        {
            if self.group_leader {
                // Negative pid = the process group (the supervisor's own:
                // it leads it). Signal 15 = SIGTERM (see the constants).
                unsafe {
                    kill(-(std::process::id() as std::os::raw::c_int), SIGTERM);
                }
            } else if let Some(pid) = self.current_child_pid() {
                unsafe {
                    kill(pid as std::os::raw::c_int, SIGTERM);
                }
            }
            // The escalation: after the grace, SIGKILL the child pid if
            // it is still alive (kill(pid, 0) — a failed probe on one's
            // OWN child means ESRCH: it is gone). The pid is read NOW
            // (the stopping flag is set — no new child is spawned after
            // this point) and moved into the thread. The record the pid
            // comes from is cleared the moment the loop reaps a child —
            // `Died` BEFORE the retry waits (bug-review r1 finding 1:
            // pre-fix a pre-serving death kept the record through the
            // gaps and this thread could SIGKILL a dead, possibly
            // REUSED pid), served after the wait — so a stop landing in
            // a retry gap reads NO child here.
            let pid = self.current_child_pid();
            std::thread::spawn(move || {
                std::thread::sleep(SHUTDOWN_GRACE);
                if let Some(pid) = pid {
                    if process_alive(pid) {
                        unsafe {
                            kill(pid as std::os::raw::c_int, SIGKILL);
                        }
                    }
                }
            });
        }
        // Windows: console ctrl-c reaches the serve child directly (the
        // child traps it — the E7S2 graceful path); the detached stop
        // request carries the child termination itself
        // (`terminate_recorded_child`, called by the poller AFTER
        // `stop()` — the ctrl-c path keeps the console behaviour, the
        // file path kills the child the kernel-frees-the-pipe-name way).
    }

    /// The current child pid (0 = none right now).
    fn current_child_pid(&self) -> Option<u32> {
        match self.child_pid.load(Relaxed) {
            0 => None,
            pid => Some(pid),
        }
    }

    /// Clears the child record — the loop's single clearing point (bug-
    /// review r1 finding 1's root). A child that ended — died BEFORE
    /// serving (`StartCheck::Died`, reaped by the start-check's
    /// `try_wait`) OR ended after serving (reaped by the loop's wait) —
    /// is no longer named. The stop paths (the Windows
    /// [`terminate_recorded_child`], the POSIX escalation above) read
    /// through [`current_child_pid`](Self::current_child_pid): with the
    /// record cleared they find NO child — even across a retry gap.
    /// (Pre-fix the `Died` arm kept the record through the `Action::Wait`
    /// gaps — up to ~31 s across the schedule — and a stop landing there
    /// could open/signal a dead, possibly REUSED pid.)
    fn clear_child_pid(&self) {
        self.child_pid.store(0, Relaxed);
    }
}

/// Whether a process (same user — the trust boundary) is still alive:
/// `kill(pid, 0)` — 0 = alive; on one's OWN child a failure is ESRCH
/// (gone); EPERM cannot happen (same user) and would read as "gone"
/// too (the lean reading — documented). The E7S5 pid-file contract's
/// liveness probe (`start`'s refusal, `stop`'s pre-check, the claim's
/// stale-pid cleanup) — pub(crate) for [`crate::server_control`].
#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    unsafe { kill(pid as std::os::raw::c_int, 0) == 0 }
}

/// The Windows twin of [`process_alive`] (the E7S5 pid-file contract):
/// `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` +
/// `GetExitCodeProcess` — a NULL handle means no such process (or no
/// access; same user ⇒ gone), a non-`STILL_ACTIVE` exit code means the
/// process ended (its object may still exist while handles are open —
/// the exit code is the truth). windows-sys is already the channel's
/// dependency (D-8 — no new crate, no new feature: `Win32_System_Threading`
/// is declared in Cargo.toml).
#[cfg(windows)]
pub(crate) fn process_alive(pid: u32) -> bool {
    // STILL_ACTIVE (259) — the Windows convention (winbase.h): the exit
    // code of a still-running process. Declared locally (the constant is
    // a convention, not an export the channel needed).
    const STILL_ACTIVE: u32 = 259;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        // The inherit flag is `windows_sys::core::BOOL` = i32 in
        // windows-sys 0.101 (NOT `bool` — 0 = FALSE; the isolated
        // x86_64-pc-windows-msvc type-check caught the `false` first).
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let alive = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE;
        CloseHandle(handle);
        alive
    }
}

// ── the E7S5 pid file + the stop-request poller ─────────────────────────

/// The supervisor's pid-file path (`<data-dir>/supervisor.pid`).
pub(crate) fn supervisor_pid_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SUPERVISOR_PID_NAME)
}

/// The stop-request path (`<data-dir>/stop.request`).
pub(crate) fn stop_request_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STOP_REQUEST_NAME)
}

/// The recorded supervisor pid (None = absent, unreadable, unparseable
/// OR out of range — the claim treats all of them as "no live
/// supervisor"). The range guard (bug-review r1 finding 2): a recorded
/// `0` or a pid ≥ 2^31 is no process pid — POSIX `kill` reads 0 as the
/// CALLER's process group (`kill(0, SIGTERM)` would signal the stop
/// command's own shell job) and anything ≥ 2^31 wraps negative through
/// `as c_int` (a group/broadcast signal); rejecting them here keeps
/// every consumer (`request_stop`'s SIGTERM, `process_alive`'s probe,
/// the claim's stale cleanup) single-process. A tampered pid file is
/// outside the 0700-dir trust model (self-harm only) — the guard is
/// the belt that keeps the documented single-process limit honest.
pub(crate) fn read_supervisor_pid(data_dir: &Path) -> Option<u32> {
    let content = std::fs::read_to_string(supervisor_pid_path(data_dir)).ok()?;
    let pid: u32 = content.split_whitespace().next()?.parse().ok()?;
    if pid == 0 || pid >= 1 << 31 {
        return None;
    }
    Some(pid)
}

/// What claiming the pid file decided (the second-supervisor refusal —
/// the pid file's lean stand-in for p4's `supervisor.sock`, D-3).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PidClaim {
    /// This process owns the pid file now.
    Claimed,
    /// A LIVE supervisor owns it (pid) — the refusal input.
    LiveOther(u32),
}

/// Claims `<data-dir>/supervisor.pid` (create_new) with the stale-pid
/// cleanup: a recorded pid that is no longer alive — or content that
/// will not parse — is replaced (the previous supervisor died without
/// removing it); a LIVE recorded pid is [`PidClaim::LiveOther`] (the
/// caller refuses — two supervisors never coexist on one data dir). A
/// claim/removal race between two simultaneous starts converges (the
/// loser sees the winner's live pid on the next attempt).
pub(crate) fn claim_supervisor_pid_file(data_dir: &Path) -> Result<PidClaim> {
    let path = supervisor_pid_path(data_dir);
    for _ in 0..3 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                use std::io::Write;
                let _ = writeln!(file, "{}", std::process::id());
                return Ok(PidClaim::Claimed);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("opening the supervisor pid file {}", path.display()))
            }
        }
        // The file exists: a live recorded pid is another supervisor;
        // a dead/unparseable one is a crashed holder's — replaced.
        match read_supervisor_pid(data_dir) {
            Some(pid) if process_alive(pid) => return Ok(PidClaim::LiveOther(pid)),
            _ => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    bail!(
        "the supervisor pid file {} stayed contested — another process keeps claiming it",
        path.display()
    )
}

/// Removes the supervisor's pid file on exit — ONLY while it still
/// names this process (the own-guard, the channel take guard's token
/// pattern's pid twin: a file that changed hands is not ours to remove).
/// Best effort (the stale-pid cleanup is the backstop).
pub(crate) fn remove_supervisor_pid_file(data_dir: &Path) {
    if read_supervisor_pid(data_dir) == Some(std::process::id()) {
        let _ = std::fs::remove_file(supervisor_pid_path(data_dir));
    }
}

/// Asks the supervisor of `data_dir` to stop (the E7S5 stop mechanism —
/// [`crate::server_control::stop`]'s signal half): POSIX sends SIGTERM
/// to the recorded pid (the E7S3 path — the watcher kills the child's
/// process group; ESRCH — the supervisor ended in the race — reads as
/// done, the caller's bounded wait decides); Windows writes the
/// stop-request file the supervisor's poller consumes (the content —
/// the target pid — is for diagnosis; the presence is the signal).
#[cfg(unix)]
pub(crate) fn request_stop(_data_dir: &Path, target_pid: u32) -> Result<()> {
    let rc = unsafe { kill(target_pid as std::os::raw::c_int, SIGTERM) };
    if rc != 0 {
        let errno = std::io::Error::last_os_error();
        // ESRCH (3): the supervisor is gone — not a stop failure (the
        // caller's wait phase sees the dead pid + the released
        // channel and reports the truth either way).
        if errno.raw_os_error() == Some(3) {
            return Ok(());
        }
        bail!("signalling the supervisor (pid {target_pid}) failed: {errno}");
    }
    Ok(())
}

/// The Windows twin of [`request_stop`]: the stop-request file the
/// supervisor's poller consumes (the content — the target pid — is for
/// diagnosis; the presence is the signal).
#[cfg(windows)]
pub(crate) fn request_stop(data_dir: &Path, target_pid: u32) -> Result<()> {
    let path = stop_request_path(data_dir);
    std::fs::write(&path, format!("{target_pid}\n"))
        .with_context(|| format!("writing the stop request {}", path.display()))
}

/// Spawns the stop-request poller (the E7S5 Windows stop mechanism —
/// the file is the cross-process stop a detached supervisor can hear;
/// the thread runs on EVERY platform: the POSIX path is the safety net
/// and the cross-platform e2e coverage of the Windows mechanism). The
/// thread lives until the process ends (the same posture as the parked
/// signal watcher — `main`'s `process::exit` ends it); a stop request
/// sets the stopping flag (the idempotent shutdown path) and, on
/// Windows, terminates the recorded child by pid (a detached Windows
/// child has no console to ctrl-c — TerminateProcess is the
/// kernel-frees-the-pipe-name path, the E7S1 release), then consumes
/// the file (a failed removal just re-fires the idempotent stop).
fn spawn_stop_poller(data_dir: PathBuf, state: Arc<SupervisorState>) -> Result<()> {
    std::thread::Builder::new()
        .name("stop-poller".to_string())
        .spawn(move || {
            let path = stop_request_path(&data_dir);
            loop {
                if path.exists() {
                    state.stop();
                    #[cfg(windows)]
                    terminate_recorded_child(&state);
                    let _ = std::fs::remove_file(&path);
                }
                std::thread::sleep(STOP_POLL);
            }
        })
        .context("spawning the stop-request poller thread")?;
    Ok(())
}

/// Terminates the recorded serve child by pid (the E7S5 Windows stop
/// path — the poller calls it AFTER [`SupervisorState::stop`]; the
/// ctrl-c path does NOT (the console reaches the child there — the
/// E7S3 behaviour stays)). The record is cleared the moment the loop
/// reaps a child ([`SupervisorState::clear_child_pid`] — `Died`: BEFORE
/// the retry waits; served: after the wait), so the "no child right
/// now" guard below holds across a backoff/retry gap; the residual
/// pid-reuse window is the instant between a child's death and the
/// loop's clearing (the loop reaps promptly — microseconds wide), the
/// same documented class as the POSIX escalation's (Windows does not
/// recycle a pid immediately). Pre-fix the `Died` arm kept the record
/// through the retry gaps — a stop landing there could open/signal a
/// dead, possibly REUSED pid (bug-review r1 finding 1).
#[cfg(windows)]
fn terminate_recorded_child(state: &SupervisorState) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    let Some(pid) = state.current_child_pid() else {
        return; // no child right now (a backoff gap) — nothing to kill
    };
    unsafe {
        // OpenProcess returns NULL on failure (NOT INVALID_HANDLE_VALUE
        // — that is the CreateFile/CreateNamedPipe convention); a NULL
        // handle means the child is gone (or no access — same user ⇒
        // gone): nothing to do. The inherit flag is BOOL = i32 (0 =
        // FALSE — see the `process_alive` twin's note).
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return;
        }
        let _ = TerminateProcess(handle, 1);
        CloseHandle(handle);
    }
}

/// Whether the current process leads its process group (`getpgid(0) ==
/// getpid()`) — the group-kill safety gate (a group that is NOT led may
/// contain foreign processes; the shutdown then degrades to the child
/// pid — never a blind `kill(-pid, ...)`).
#[cfg(unix)]
fn is_process_group_leader() -> bool {
    unsafe { getpgid(0) as u32 == std::process::id() }
}

/// The POSIX detach (the story's "detached, leads a process group"):
/// `setsid` — a new session + process group with the caller as leader
/// (the `serve` child then JOINs it). EPERM (already a group leader —
/// an interactive shell with job control) is fine: the group is led
/// either way. The return says whether the group IS led (the
/// group-kill gate — an exotic `setsid` failure degrades the shutdown
/// to the child pid, never to a foreign group).
#[cfg(unix)]
fn detach_into_own_session() -> bool {
    unsafe {
        setsid();
    }
    is_process_group_leader()
}

/// The Windows lean equivalent: no session/group primitive in std — the
/// supervisor stays a plain process (documented deviation; the
/// console-ctrl-c path + the kernel-freed pipe name carry the stop).
#[cfg(not(unix))]
fn detach_into_own_session() -> bool {
    false
}

// ── supervise (the entry) ────────────────────────────────────────────────

/// `pi-rust supervise` — the detached supervisor (D30 entry). The E7S5
/// pid phase runs FIRST (the data dir privately created — a dir that
/// cannot work refuses with the start-check wording, `supervisor.pid`
/// claimed — a live recorded pid refuses: exit 1, then a leftover stop
/// request cleared only AFTER a successful claim — a refused #2 keeps
/// the live #1's ask), then detaches (POSIX), spawns the `serve` child,
/// restarts it after a crash (1/2/4/8/16 s backoff), refuses a start
/// that will not come up, and kills the child's group on SIGINT/SIGTERM
/// or a stop.request file. Exit codes per the repo convention: 0 clean (stop /
/// graceful shutdown), the child's code on a start-check refusal (p4
/// parity), 1 fatal (a spawn failure, a silent start, the pid-phase
/// refusals). The pid file is removed on EVERY exit path (the own-pid
/// guard — a hard kill's leftover is the stale-pid cleanup's input).
pub async fn supervise(args: &[String]) -> Result<i32> {
    let Some(parsed) = parse_supervise_args(args)? else {
        println!("{SUPERVISE_HELP}");
        return Ok(0);
    };
    let data_dir = match parsed.data_dir {
        Some(d) => d,
        None => crate::server::layout::data_dir()?,
    };
    // The E7S5 pid phase BEFORE the detach (the detach's constraint is
    // "before the child spawn" — the refusals must land before any
    // spawn): the dir first (0700 when pi-rust creates it — the same
    // rule the child's take follows; a dir that cannot work refuses
    // here with the start-check wording), then the pid claim; a leftover
    // stop request is cleared only AFTER a successful claim (the review
    // Q1: pre-fix the removal ran BEFORE the claim — a REFUSED second
    // supervisor deleted a stop.request pending for the LIVE first one.
    // A successful #2 clearing its predecessor's request post-claim is
    // equally correct: the predecessor is gone — that is why the claim
    // succeeded).
    crate::server::ensure_data_dir(&data_dir).with_context(|| {
        format!(
            "the data dir {} cannot work — refusing to start a build that will not start",
            data_dir.display()
        )
    })?;
    match claim_supervisor_pid_file(&data_dir)? {
        PidClaim::Claimed => {}
        PidClaim::LiveOther(pid) => {
            say(&format!(
                "another supervisor already runs on {} (pid {pid}) — refusing to start a second one",
                data_dir.display()
            ));
            return Ok(1);
        }
    }
    let _ = std::fs::remove_file(stop_request_path(&data_dir));
    // Resolve the data dir ONCE (the child must not re-resolve a
    // different one — the start-check probes THIS dir's channel).
    let parsed = SuperviseArgs {
        data_dir: Some(data_dir.clone()),
        ..parsed
    };
    // The detach (before any spawn — the session/group must be led when
    // the child is spawned so the child joins it).
    let group_leader = detach_into_own_session();
    let state = Arc::new(SupervisorState::new(group_leader));
    // The signal watcher BEFORE the loop: a stop arriving during the
    // first start-check must be caught (the E7S2 stopper ordering).
    let watcher_state = Arc::clone(&state);
    let watcher = tokio::spawn(async move { wait_for_shutdown_signal(watcher_state).await });
    // The stop-request poller (the E7S5 Windows stop mechanism — every
    // platform; spawned after the watcher so the signal handlers are up
    // before a file-triggered stop can signal the group). A spawn
    // failure is fatal (the Windows stop would have no mechanism) — and
    // takes the pid file with it (the claim above must not leak).
    if let Err(e) = spawn_stop_poller(data_dir.clone(), Arc::clone(&state)) {
        remove_supervisor_pid_file(&data_dir);
        return Err(e);
    }
    let loop_state = Arc::clone(&state);
    let loop_parsed = parsed;
    // The loop is blocking (std Child::wait, the poll sleeps) — the
    // spawn_blocking task is the supervision; the watcher ends with the
    // process.
    let supervision = tokio::task::spawn_blocking(move || run_supervision(loop_parsed, loop_state));
    let result = match supervision.await {
        Ok(result) => result,
        Err(e) => Err(anyhow::anyhow!("the supervision task failed: {e}")),
    };
    watcher.abort();
    // The pid file goes on EVERY exit path (clean, refusal, error — the
    // own-pid guard inside).
    remove_supervisor_pid_file(&data_dir);
    result
}

/// The supervision loop (the p4 `supervise` function's shape, lean):
/// spawn → start-check → wait → decide, until a stop, a clean end or a
/// refusal.
fn run_supervision(parsed: SuperviseArgs, state: Arc<SupervisorState>) -> Result<i32> {
    // `supervise()` resolved the data dir before the loop (the child
    // gets the same dir the start-check probes).
    let data_dir = match &parsed.data_dir {
        Some(d) => d.clone(),
        None => crate::server::layout::data_dir()?,
    };
    let mut starts = Starts::new();
    loop {
        if state.stopping.load(Relaxed) {
            say("stopping — the server was stopped, not crashed");
            return Ok(0);
        }
        let started = Instant::now();
        let mut child = spawn_serve_child(&parsed, &data_dir, &state)?;
        say(&format!("the server starts (pid {})", child.id()));
        // The start-check: the child SERVES when it answers a `ping` on
        // the channel (the lean "listening" — no child-side protocol,
        // `serve` unmodified).
        match start_check(&data_dir, &mut child, &state) {
            StartCheck::Served => {
                // The served confirmation (the e2e's deterministic gate
                // before it kills the child — the start-check's own
                // proof, p4's "listening" line's lean twin).
                say(&format!("the server serves (pid {})", child.id()));
            }
            StartCheck::Died(status) => {
                // The child is dead AND REAPED (the start-check's
                // `try_wait`): the record must not name it through the
                // `Action::Wait` retry gaps — a stop landing there (the
                // Windows terminate / the POSIX escalation) would
                // open/signal a dead, possibly REUSED pid (bug-review r1
                // finding 1). The served path clears the record the same
                // way after its wait.
                state.clear_child_pid();
                let ended = Ended {
                    code: status.code().unwrap_or(1),
                    served: false,
                    ran: started.elapsed(),
                    how: ended_how(&status),
                };
                match starts.next(&ended) {
                    Action::End(code) => {
                        if starts.failed > FAILED_START_TRIES {
                            // The give-up after the TRIES retries (p4's
                            // end-why): a restart that never came back is
                            // NOT a first-start refusal — the p4 wording,
                            // not the refusal line (bug-review finding 3).
                            say(&give_up_line(starts.failed));
                        } else if code != 0 {
                            say(&format!(
                                "the server did not come up ({}) — refusing to start a build that will not start",
                                ended.how
                            ));
                        }
                        return Ok(code);
                    }
                    Action::RestartNow => continue,
                    Action::Wait(wait, why) => {
                        say(&why);
                        if interruptible_sleep(wait, &state) {
                            return Ok(0);
                        }
                        continue;
                    }
                }
            }
            StartCheck::Stopping => {
                terminate_child(&mut child);
                return Ok(0);
            }
            StartCheck::Silent => {
                say(&format!(
                    "the server did not answer on the channel within {} — refusing",
                    START_CHECK_TIMEOUT.as_secs()
                ));
                terminate_child(&mut child);
                bail!(
                    "the served start-check timed out — the server never answered on the channel"
                );
            }
            StartCheck::Failed(e) => {
                terminate_child(&mut child);
                return Err(e).context("watching the serve child");
            }
        }
        // Served: wait for the child to end (the stop's group SIGTERM
        // arrives through the watcher — the loop's `stopping` check
        // after the wait keeps a stop from reading as a crash).
        let status = match child.wait() {
            Ok(s) => s,
            Err(e) => {
                terminate_child(&mut child);
                return Err(e).context("waiting for the serve child");
            }
        };
        state.clear_child_pid();
        if state.stopping.load(Relaxed) {
            say("the server was stopped — releasing");
            return Ok(0);
        }
        let ended = Ended {
            code: status.code().unwrap_or(1),
            served: true,
            ran: started.elapsed(),
            how: ended_how(&status),
        };
        match starts.next(&ended) {
            Action::End(code) => return Ok(code),
            Action::RestartNow => {
                say("the server asked to restart (RESTART_EXIT) — starting it again at once");
                continue;
            }
            Action::Wait(wait, why) => {
                say(&why);
                if interruptible_sleep(wait, &state) {
                    return Ok(0);
                }
            }
        }
    }
}

/// Spawns the `serve` child: the SAME binary, the `serve` subcommand,
/// the parsed dirs passed through; the child JOINs the supervisor's
/// process group (no new session/group — the p4 shape). The child's
/// stdio is inherited (the lean logging: the spawner captures it; p4's
/// log-file layout is an E7S5/E7S6 follow-up).
fn spawn_serve_child(
    parsed: &SuperviseArgs,
    data_dir: &Path,
    state: &SupervisorState,
) -> Result<Child> {
    let exe = std::env::current_exe()
        .context("resolving the current executable (the serve child is the same binary)")?;
    let mut cmd = Command::new(exe);
    let mut args = serve_child_args(parsed);
    // The child's data dir is always explicit (the supervisor resolved
    // it once — the child must not re-resolve a different one).
    if !args.iter().any(|a| a == "--data-dir") {
        args.push("--data-dir".to_string());
        args.push(data_dir.display().to_string());
    }
    cmd.args(args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let child = cmd
        .spawn()
        .context("spawning the serve child (the same binary, serve subcommand)")?;
    state.child_pid.store(child.id(), Relaxed);
    Ok(child)
}

/// How a start-check ended.
enum StartCheck {
    /// The child SERVED (it answered a `ping` on the channel).
    Served,
    /// The child died before serving (the refusal input).
    Died(ExitStatus),
    /// The stop arrived mid-check (the child is terminated, the loop
    /// ends clean).
    Stopping,
    /// The child is alive but never answered within the deadline —
    /// refused (killed, exit 1).
    Silent,
    /// `try_wait` failed (exotic — the child bookkeeping broke).
    Failed(anyhow::Error),
}

/// A ping answer counts as the CHILD's served state only when it echoes
/// the child's pid (`{"pong": true, "pid": …}` — server_cli `handle()`):
/// a neighbour's answer on the same data dir (a second supervisor, a held
/// channel) is nobody's served — the child's death then reads as the
/// first-start refusal, not a crash loop (p4's named "another server on
/// the directory" case; supervisor.ts:9-10).
fn answer_is_own_served(response: &Response, child_pid: u32) -> bool {
    response.success
        && response
            .data
            .as_ref()
            .and_then(|d| d.get("pid"))
            .and_then(|v| v.as_u64())
            == Some(u64::from(child_pid))
}

/// The start-check (the lean `start-check.ts`): poll the E7S1 channel —
/// a `ping` answer echoing the child's pid = the child serves (its store
/// open, its channel bound: p4's "listening"). A child that dies first =
/// the refusal input; a stop mid-check ends the check; a child alive but
/// silent past [`START_CHECK_TIMEOUT`] is refused.
fn start_check(data_dir: &Path, child: &mut Child, state: &SupervisorState) -> StartCheck {
    let deadline = Instant::now() + START_CHECK_TIMEOUT;
    let path = socket_path(data_dir);
    let request = crate::server::Request::new("ping", json!({}));
    loop {
        if state.stopping.load(Relaxed) {
            return StartCheck::Stopping;
        }
        match child.try_wait() {
            Ok(Some(status)) => return StartCheck::Died(status),
            Ok(None) => {}
            Err(e) => return StartCheck::Failed(anyhow::anyhow!(e)),
        }
        match exchange(&path, &request, PROBE_TIMEOUT) {
            // NobodyHeld (not bound yet / stale), TimedOut (a silent
            // holder — exotic), an error (a transient connect failure):
            // none of these is "served" — keep polling until the
            // deadline or the child's death. A NEIGHBOUR's answer (a
            // second supervisor on the same data dir — its child's ping
            // echoes ITS pid, not this child's) is nobody's served
            // either: the polling continues until the child's own death
            // reads as the first-start refusal (bug-review finding 1 —
            // pre-fix, the neighbour's answer read as a served crash and
            // the crash path looped forever).
            Ok(Exchange::Answered(response)) if answer_is_own_served(&response, child.id()) => {
                return StartCheck::Served
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return StartCheck::Silent;
        }
        std::thread::sleep(START_CHECK_POLL);
    }
}

/// The graceful stop of one child (the stop-mid-check / the silent
/// refusal): SIGTERM (POSIX — `serve`'s graceful path releases the
/// lock), [`SHUTDOWN_GRACE`] to end, then SIGKILL + reap. Windows:
/// `Child::kill` (TerminateProcess — the kernel frees the pipe's name).
fn terminate_child(child: &mut Child) {
    #[cfg(unix)]
    unsafe {
        kill(child.id() as std::os::raw::c_int, SIGTERM);
    }
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// A sleep the stop can cut short (the backoff wait / the retry wait):
/// 100 ms slices; `true` = the stop arrived (the server was STOPPED,
/// not crashed — p4's rule: the supervisor ends 0).
fn interruptible_sleep(wait: Duration, state: &SupervisorState) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if state.stopping.load(Relaxed) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(std::cmp::min(Duration::from_millis(100), deadline - now));
    }
}

/// The supervisor's own lines (the lean log — stderr; p4's
/// `logs/server.log` + `start.json` are E7S5/E7S6 follow-ups).
fn say(text: &str) {
    eprintln!("supervisor: {text}");
}

/// Waits for the shutdown ask: SIGINT/SIGTERM (POSIX) / console ctrl-c
/// (Windows — the child gets it too through the console; the watcher
/// only ends the loop). The signal handlers stay REGISTERED until the
/// process ends: the group SIGTERM the watcher sends hits the supervisor
/// ITSELF (it leads the group) — the live tokio handler catches it
/// instead of letting the default action kill us mid-shutdown.
#[cfg(unix)]
async fn wait_for_shutdown_signal(state: Arc<SupervisorState>) {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt()).expect("registering the SIGINT handler");
    let mut terminate = signal(SignalKind::terminate()).expect("registering the SIGTERM handler");
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    state.stop();
    // The handlers stay REGISTERED until the process ends (the watcher
    // task is aborted at exit): the group SIGTERM above hits the
    // supervisor ITSELF (it leads the group) — dropping the Signal
    // streams would restore the default actions and a queued second
    // SIGTERM would then kill us mid-shutdown. Park instead (the task
    // ends with the process).
    std::future::pending::<()>().await;
}

/// The Windows waiter: console ctrl-c (the E7S2 daemon's shape — the
/// registration ERROR must not read as the signal; the `.expect`
/// posture mirrors `server_cli`).
#[cfg(not(unix))]
async fn wait_for_shutdown_signal(state: Arc<SupervisorState>) {
    tokio::signal::ctrl_c()
        .await
        .expect("registering the ctrl-c handler");
    state.stop();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh temp dir (the pid-file tests — no socket binds here, so
    /// the short-path budget does not apply; the 8-hex keeps them unique).
    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-e7s3-{}-{}",
            tag,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A pid that is dead AND reaped (a spawned short-lived child) — the
    /// stale-pid cleanup's input (the reuse window is negligible; the
    /// test runs immediately).
    fn dead_pid() -> u32 {
        #[cfg(unix)]
        let mut child = std::process::Command::new("true").spawn().unwrap();
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let _ = child.wait();
        pid
    }

    /// The E7S5 pid-file contract: claim (create_new), the stale-pid
    /// cleanup (a dead or unparseable recorded pid is replaced), the
    /// live-pid refusal (a second supervisor), and the removal own-guard
    /// (a foreign pid file is not ours to remove).
    #[test]
    fn the_pid_file_claim_replaces_a_stale_pid_and_refuses_a_live_one() {
        let dir = temp_dir("pid");
        assert_eq!(claim_supervisor_pid_file(&dir).unwrap(), PidClaim::Claimed);
        assert_eq!(read_supervisor_pid(&dir), Some(std::process::id()));
        // A live recorded pid (ours — the guard is the liveness, not the
        // identity) → LiveOther (the refusal input).
        assert_eq!(
            claim_supervisor_pid_file(&dir).unwrap(),
            PidClaim::LiveOther(std::process::id())
        );
        // A DEAD recorded pid → replaced (the stale-pid cleanup).
        std::fs::write(supervisor_pid_path(&dir), format!("{}\n", dead_pid())).unwrap();
        assert_eq!(claim_supervisor_pid_file(&dir).unwrap(), PidClaim::Claimed);
        // Unparseable content → replaced too (not a live supervisor).
        std::fs::write(supervisor_pid_path(&dir), b"not a pid\n").unwrap();
        assert_eq!(claim_supervisor_pid_file(&dir).unwrap(), PidClaim::Claimed);
        // The removal own-guard: a foreign pid stays, our own goes.
        std::fs::write(supervisor_pid_path(&dir), b"4242\n").unwrap();
        remove_supervisor_pid_file(&dir);
        assert!(
            supervisor_pid_path(&dir).exists(),
            "a foreign pid file is not ours to remove"
        );
        std::fs::write(
            supervisor_pid_path(&dir),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        remove_supervisor_pid_file(&dir);
        assert!(
            !supervisor_pid_path(&dir).exists(),
            "our own pid file is removed"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The out-of-range recorded pid (bug-review r1 finding 2): `0` —
    /// POSIX `kill(0, …)` signals the CALLER's process group — and any
    /// pid ≥ 2^31 (which wraps negative through `as c_int` → a
    /// group/broadcast signal) read as UNPARSEABLE: the stale-cleanup
    /// path owns them (the claim REPLACES the file — pre-fix `0` read
    /// as a LIVE recorded pid, because `kill(0, 0)` probes the caller's
    /// own group → `LiveOther(0)` → a refusal no start could recover
    /// from). A normal pid reads.
    #[test]
    fn an_out_of_range_recorded_pid_reads_as_unparseable() {
        let dir = temp_dir("pidrange");
        let contents = ["0\n", "2147483648\n", "4294967295\n"]; // u32::MAX
        for content in contents {
            std::fs::write(supervisor_pid_path(&dir), content.as_bytes()).unwrap();
            assert_eq!(
                read_supervisor_pid(&dir),
                None,
                "{content:?} is not a recordable pid"
            );
            // The stale cleanup owns it: the claim REPLACES the file.
            assert_eq!(claim_supervisor_pid_file(&dir).unwrap(), PidClaim::Claimed);
        }
        // A normal pid still reads (the guard is the range, not the parse).
        std::fs::write(supervisor_pid_path(&dir), b"4242\n").unwrap();
        assert_eq!(read_supervisor_pid(&dir), Some(4242));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The pre-serving death clears the child record (bug-review r1
    /// finding 1): the `Died` arm's first act and the served path's
    /// clearing go through the SAME named root — afterwards the stop
    /// paths (the Windows `terminate_recorded_child`, the POSIX
    /// escalation) read NO child, even across a retry gap (pre-fix a
    /// child that died BEFORE serving kept its pid recorded through the
    /// `Action::Wait` gaps — up to ~31 s across the schedule — and a
    /// stop landing there could open/signal a dead, possibly REUSED
    /// pid). The wiring itself is the one-line call at the `Died` arm;
    /// the state root is what every stop path consumes.
    #[test]
    fn a_child_that_died_before_serving_is_not_named_by_the_stop_paths() {
        let state = SupervisorState::new(false);
        // The spawn records the child (`spawn_serve_child`).
        state.child_pid.store(4242, Relaxed);
        assert_eq!(state.current_child_pid(), Some(4242));
        // The Died arm (pre-serving, reaped by the start-check) and the
        // served path clear through the same root:
        state.clear_child_pid();
        assert_eq!(
            state.current_child_pid(),
            None,
            "a reaped child is not named — a retry gap reads no child"
        );
        // Idempotent (a repeated clear / a second stop changes nothing).
        state.clear_child_pid();
        assert_eq!(state.current_child_pid(), None);
    }

    /// The POSIX stop mechanism: SIGTERM to the recorded pid (the E7S3
    /// path — a spawned sleeper ends on the signal, not clean). The
    /// Windows twin (the stop-request file) is covered by the e2e on the
    /// Windows runner (the write is trivial; the poller is the logic).
    #[cfg(unix)]
    #[test]
    fn request_stop_signals_the_recorded_pid() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn the sleeper");
        // The data dir is irrelevant on POSIX (the signal needs no file).
        request_stop(std::path::Path::new("/nonexistent"), child.id()).unwrap();
        let status = child.wait().expect("wait for the sleeper");
        assert!(
            !status.success(),
            "the SIGTERM ended the process (a signal death, not clean): {status}"
        );
    }

    /// A test `Ended` (the log wording is the production path's job —
    /// the decision tests assert the code/wait, not the message).
    fn ended_of(code: i32, served: bool, ran: Duration) -> Ended {
        Ended {
            code,
            served,
            ran,
            how: format!("exit {code}"),
        }
    }

    /// The story's schedule: 1, 2, 4, 8, 16 s — then the cap holds.
    #[test]
    fn the_backoff_schedule_is_1_2_4_8_16_and_caps() {
        let mut b = Backoff::new();
        let waits: Vec<u64> = (0..8).map(|_| b.next().as_secs()).collect();
        assert_eq!(
            waits,
            vec![1, 2, 4, 8, 16, 16, 16, 16],
            "the story's 1/2/4/8/16 + cap"
        );
    }

    #[test]
    fn restart_exit_restarts_at_once_and_resets_the_schedule() {
        let mut starts = Starts::new();
        // A served start that crashes: the backoff moves on (1 s).
        let crash = ended_of(1, true, Duration::from_secs(2));
        assert!(matches!(starts.next(&crash), Action::Wait(..)));
        // RESTART_EXIT (75 — p4 `files.ts:515`): started again AT ONCE,
        // and the schedule resets (the NEXT crash waits 1 s again, not
        // 2 s).
        let ask = ended_of(RESTART_EXIT, true, Duration::from_secs(3));
        assert_eq!(starts.next(&ask), Action::RestartNow);
        let crash2 = ended_of(1, true, Duration::from_secs(2));
        assert_eq!(
            wait_of(&mut starts, &crash2),
            Duration::from_secs(1),
            "the schedule reset"
        );
        // RESTART_EXIT wins even before a start served (p4 checks it
        // first).
        let mut fresh = Starts::new();
        let early = ended_of(RESTART_EXIT, false, Duration::from_secs(0));
        assert_eq!(fresh.next(&early), Action::RestartNow);
    }

    /// The start-check refusal: a FIRST start that dies before serving
    /// ends the supervision with the child's code (p4: "the supervisor
    /// ends with its exit code" — no loop on a broken build).
    #[test]
    fn a_first_start_that_dies_before_serving_is_refused() {
        let mut starts = Starts::new();
        let died = ended_of(1, false, Duration::from_millis(50));
        assert_eq!(starts.next(&died), Action::End(1));
        // A clean exit before serving also ends (exit 0 — a stop).
        let mut starts2 = Starts::new();
        let clean = ended_of(0, false, Duration::from_secs(1));
        assert_eq!(starts2.next(&clean), Action::End(0));
        // And a served start exiting 0 is a clean stop (the p4 "exit 0
        // is a stop").
        let mut starts3 = Starts::new();
        let stopped = ended_of(0, true, Duration::from_secs(10));
        assert_eq!(starts3.next(&stopped), Action::End(0));
    }

    /// The failed-restart retries (p4's `TRIES` = 5): 1, 2, 4, 8, 16 s
    /// apart, then give up — and a start that serves clears the failed
    /// count.
    #[test]
    fn failed_restarts_are_tried_five_times_then_given_up() {
        assert_eq!(retry_wait(1), Duration::from_secs(1));
        assert_eq!(retry_wait(2), Duration::from_secs(2));
        assert_eq!(retry_wait(3), Duration::from_secs(4));
        assert_eq!(retry_wait(4), Duration::from_secs(8));
        assert_eq!(retry_wait(5), Duration::from_secs(16));
        let mut starts = Starts::new();
        // One start served (a crash — code 0 + served would end clean);
        // the refusal path no longer applies to later starts.
        starts.next(&ended_of(1, true, Duration::from_secs(1)));
        // Now restarts that die before serving retry on the TRIES
        // schedule.
        let died = || ended_of(1, false, Duration::from_millis(30));
        for tries in 1..=FAILED_START_TRIES {
            match starts.next(&died()) {
                Action::Wait(wait, why) => {
                    assert_eq!(wait, retry_wait(tries), "try {tries}");
                    assert!(
                        why.contains(&format!("{} of {FAILED_START_TRIES}", tries)),
                        "{why}"
                    );
                }
                other => panic!("try {tries} must wait, got {other:?}"),
            }
        }
        // The 6th failure gives up (with the child's code).
        assert_eq!(starts.next(&died()), Action::End(1));
        // A start that serves clears the failed count (a later failed
        // restart starts over at try 1 — not continuing at try 2).
        let mut starts2 = Starts::new();
        starts2.next(&ended_of(1, true, Duration::from_secs(1)));
        assert!(matches!(
            starts2.next(&died()),
            Action::Wait(w, _) if w == Duration::from_secs(1)
        ));
    }

    /// The settled-run reset through the full decision path: a served
    /// crash after a SHORT run doubles; after a SETTLED run (>= 60 s,
    /// p4's `SETTLED_MS`) it is the first wait again.
    #[test]
    fn the_settled_run_resets_the_crash_backoff() {
        let mut starts = Starts::new();
        let short = ended_of(1, true, Duration::from_secs(5));
        assert_eq!(wait_of(&mut starts, &short), Duration::from_secs(1));
        let short2 = ended_of(1, true, Duration::from_secs(5));
        assert_eq!(wait_of(&mut starts, &short2), Duration::from_secs(2));
        // A settled run: the schedule resets to 1 s.
        let settled = ended_of(1, true, SETTLED_RUN);
        assert_eq!(wait_of(&mut starts, &settled), Duration::from_secs(1));
    }

    /// `RESTART_EXIT` = 75 — the p4 value (`files.ts:515`); the story
    /// names the constant, the value comes from the source.
    #[test]
    fn restart_exit_is_75_per_p4() {
        assert_eq!(RESTART_EXIT, 75);
    }

    /// The argument parsing: the three pass-through options + `--help`
    /// + the typed rejections (the `server_cli` shape).
    #[test]
    fn the_argument_parsing_covers_the_surface() {
        let args: Vec<String> = [
            "--data-dir",
            "/d",
            "--agent-dir",
            "/a",
            "--session-dir",
            "/s",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let parsed = parse_supervise_args(&args).unwrap().unwrap();
        assert_eq!(parsed.data_dir, Some(PathBuf::from("/d")));
        assert_eq!(parsed.agent_dir, Some(PathBuf::from("/a")));
        assert_eq!(parsed.session_dir.as_deref(), Some("/s"));
        assert!(parse_supervise_args(&["--help".to_string()])
            .unwrap()
            .is_none());
        assert!(parse_supervise_args(&["--nope".to_string()]).is_err());
        assert!(parse_supervise_args(&["--data-dir".to_string()]).is_err()); // missing value
    }

    /// The child command: the same binary's `serve` with the dirs
    /// passed through (the supervisor wraps, it does not modify).
    #[test]
    fn the_child_command_carries_the_dirs() {
        let parsed = SuperviseArgs {
            data_dir: Some(PathBuf::from("/d")),
            agent_dir: Some(PathBuf::from("/a")),
            session_dir: Some("/s".to_string()),
        };
        assert_eq!(
            serve_child_args(&parsed),
            vec![
                "serve",
                "--data-dir",
                "/d",
                "--agent-dir",
                "/a",
                "--session-dir",
                "/s"
            ]
        );
        // Nothing given: the bare `serve` (the child resolves the same
        // canonical defaults — E7S6).
        assert_eq!(serve_child_args(&SuperviseArgs::default()), vec!["serve"]);
    }

    /// The start-check's identity gate (bug-review finding 1): a ping
    /// answer counts as the CHILD's served state only when it echoes the
    /// child's pid — a neighbour's answer on the same data dir (a second
    /// supervisor) is nobody's served.
    #[test]
    fn a_ping_answer_counts_as_served_only_when_it_echoes_the_child_pid() {
        let answer = |pid: u64| Response::ok("1", "ping", Some(json!({"pong": true, "pid": pid})));
        // The child's OWN pid → served.
        assert!(answer_is_own_served(&answer(4242), 4242));
        // A neighbour's pid (a second supervisor's child answering on
        // the same data dir) → NOT this child's served state.
        assert!(!answer_is_own_served(&answer(99), 4242));
        // No pid echoed (a version-mismatched neighbour) → mismatch
        // (the polling continues; the child's death decides).
        let no_pid = Response::ok("1", "ping", Some(json!({"pong": true})));
        assert!(!answer_is_own_served(&no_pid, 4242));
        // A failed answer is never served.
        let failed = Response::err("1", "ping", "no");
        assert!(!answer_is_own_served(&failed, 4242));
    }

    /// The give-up wording (p4's end-why — `supervisor.ts:206`): the
    /// TRIES give-up path says THIS, not the first-start refusal (S-09
    /// asserts the Action; this pins the line — bug-review finding 3).
    #[test]
    fn the_give_up_line_is_p4s_wording() {
        // The failed count at give-up: TRIES + 1 (the retry that just
        // failed past the limit — p4's `tries` = `#failed.length` after
        // the push, the same).
        assert_eq!(
            give_up_line(FAILED_START_TRIES + 1),
            "the server died before it served 6 times in a row; giving up"
        );
    }

    /// The process-group helpers (POSIX): the group-kill safety gate —
    /// `getpgid(0)` reads the caller's group, `kill(-pgid, 0)` probes
    /// the group's existence (signal 0 — no delivery), and a pid that
    /// leads NO group fails the probe (ESRCH — the lean `process_alive`
    /// reading).
    #[cfg(unix)]
    #[test]
    fn the_process_group_helpers_work() {
        let pgid = unsafe { getpgid(0) };
        assert!(pgid > 0, "the test process belongs to a group");
        // The group exists (it holds at least the caller): signal 0
        // probes without delivering.
        assert_eq!(
            unsafe { kill(-pgid as std::os::raw::c_int, 0) },
            0,
            "the caller's own group probes"
        );
        // A pid that leads no group: the probe fails (ESRCH) — the
        // `process_alive` reading for the escalation thread.
        let nobody = i32::MAX;
        assert_ne!(
            unsafe { kill(-nobody, 0) },
            0,
            "no group is led by that pid"
        );
        assert!(!process_alive(nobody as u32));
        // The group-leader gate reads consistently with std's pid.
        let leader = is_process_group_leader();
        assert_eq!(leader, pgid as u32 == std::process::id());
    }

    // The test helpers (the Wait arms carry a log line the tests do not
    // assert on — the wait duration is the contract).

    fn wait_of(starts: &mut Starts, ended: &Ended) -> Duration {
        match starts.next(ended) {
            Action::Wait(wait, _) => wait,
            other => panic!("expected a wait, got {other:?}"),
        }
    }
}
