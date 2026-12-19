//! E7S4 — worker-control IPC + the server-side worker registry (D26a,
//! D31/D32 open — assumed defaults (a)/(a), [docs/decisions-open.md](../../decisions-open.md)).
//!
//! **What this is:** the server half of the worker-per-session model
//! (p4 `current-workers.ts` + `plugins/runner/worker-process.ts`, lean
//! rust-native equivalents per D24): the worker-control message set
//! riding the E7S1 channel (D32 — the worker connects to the SAME
//! `server.sock` as a client and exchanges NDJSON requests; no second
//! socket/protocol), and the [`WorkerRegistry`] that spawns one worker
//! process per session, tracks it, stops it when idle, and detects +
//! cleans up a crashed worker while the server keeps serving (D34).
//!
//! **The wire (worker → server, on the E7S1 channel):** every worker
//! control message is a regular channel [`Request`] — the worker is a
//! client of the same NDJSON request/response protocol ([`crate::server::framing`]),
//! and the server answers each with one [`Response`]. The message set:
//!
//! | command             | params                                   | answer data                          |
//! |---------------------|------------------------------------------|--------------------------------------|
//! | `worker.hello`      | `{session, pid}`                         | `{incarnation}`                      |
//! | `worker.heartbeat`  | `{session, pid}`                         | `{stop, reason}` (the server's directive) |
//! | `worker.event`      | `{session, pid, event, detail?}`         | `{ok: true}`                         |
//! | `worker.stop`       | `{session, pid, reason}`                 | `{ok: true}`                         |
//! | `worker.crash`      | `{session, pid, error}`                  | `{ok: true}`                         |
//!
//! Plus the server-internal admin command `worker.spawn` (params
//! `{session}` → `{session, pid, incarnation}`), the lean analogue of
//! p4's route starting a session's worker — the user-facing control CLI
//! stays E7S5 (D27); these commands are the internal IPC surface, not
//! user-facing commands.
//!
//! **The server cannot push (lean deviation, documented):** the E7S1
//! channel is request/response with the server as the answering side —
//! there is no server→worker push on an open connection. The server's
//! directives (stop, idle-stop) therefore ride on the heartbeat ANSWER
//! (`{stop, reason}`): a worker asked to stop learns it at its next
//! heartbeat (the interval is [`PI_RUST_WORKER_HEARTBEAT_MS`], default
//! 5 s). p4's `ipcLink` is bidirectional; the lean equivalent stays
//! inside the settled E7S1 contract (D32: "do NOT stand up a second
//! socket/protocol"). The latency is bounded by the heartbeat interval
//! and the sweeper below — documented in the report.
//!
//! **Crash detection (D34 — the crash boundary):** two paths, both
//! server-side, both leaving the server + every other worker running:
//! (1) the sweeper [`WorkerRegistry::sweep`] (every 250 ms) `try_wait`s
//! every tracked child — an exited child is reaped and its record
//! finalized (a non-zero/signal exit = crash); (2) a worker whose
//! heartbeats stall past [`WorkerKnobs::stall`] (p4's 30 s worker-stall
//! number) is declared crashed, killed and cleaned up. A worker can
//! also REPORT its own crash (`worker.crash`, the worker's panic hook)
//! — the fast path for a panic the OS still contains. A cleaned-up
//! crash leaves a corelog line (serve's stderr) and NO record (D34:
//! "cleans up that session's worker record"); the session's next
//! `worker.spawn` starts a fresh worker (a new incarnation).
//!
//! **Idle-stop (D33):** a worker with no session activity (no
//! `worker.hello`/`worker.event` — heartbeats are LIVENESS, never
//! activity) for [`WorkerKnobs::idle`] (default 5 min — p4's `IDLE_MS`
//! in `server.ts`, parity) is marked for stop; the sweeper/heartbeat
//! answer tells it; it closes bounded (its own `FORCED_EXIT`, p4's
//! 3 s) and says `worker.stop` before exiting.
//!
//! **Incarnations (p4 `current-workers.ts` parity):** every spawn of a
//! session gets the next incarnation number (per server process — an
//! identity, not an order; p4 uses the process clock, we use a counter:
//! lean deviation, same identity semantics). A replaced worker's late
//! report carries its own pid/incarnation and matches nothing.
//!
//! **Timing knobs (env — test/dev knobs until E7S5 may promote them to
//! flags/settings):** `PI_RUST_WORKER_HEARTBEAT_MS` (5000),
//! `PI_RUST_WORKER_STALL_MS` (30000 — p4's 30 s), `PI_RUST_WORKER_IDLE_MS`
//! (300000 — p4 `IDLE_MS`), `PI_RUST_WORKER_SERVER_SILENCE_MS` (300000 —
//! p4 `SERVER_SILENCE_MS`, read by the WORKER for its own link close).
//! The server reads stall/idle; the worker process ([`crate::worker`])
//! reads heartbeat/server-silence — both from the SAME env (the worker
//! is spawned by the server, so it inherits the server's env: one
//! setting drives both sides).
//!
//! **The process lock (p4 `processLock` analogue):** the worker takes a
//! kernel-held exclusive lock on `<data-dir>/workers/<session>.lock`
//! BEFORE opening its session file — p4's order ("a previous worker
//! that still closes it finishes first"). POSIX: `flock(LOCK_EX|LOCK_NB)`
//! (raw ABI, the E7S3 rule — no `libc` crate); Windows: an exclusive
//! `CreateFileW` (share mode 0, raw ABI). Both are released by the
//! kernel at ANY process exit (even SIGKILL — no stale-file problem),
//! and both block a second holder for the worker's `--lock-wait`
//! (default 30 s), then fail naming the lock (p4's start-timeout
//! message shape). See [`WorkerLock`].
//!
//! **Trust:** the session id is a trust boundary (it names a path
//! segment — the lock file): [`valid_session_id`] (p4's `SESSION_ID`
//! regex, `worker-process.ts`) is enforced at `worker.spawn` and again
//! at the worker entry. The channel itself is the E7S1 trust model
//! (0700 data dir, the OS user, no token).

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::corelog;

// ── timing knobs (the env contract, above) ───────────────────────────────

/// The default heartbeat interval (worker → server): 5 s. Not a p4
/// number (p4's links are push-based); the lean pull-equivalent needs a
/// cadence — 5 s bounds the stop-directive latency and keeps the channel
/// quiet. Overridable: `PI_RUST_WORKER_HEARTBEAT_MS`.
pub const DEFAULT_HEARTBEAT: Duration = Duration::from_millis(5000);

/// The stall timeout — p4 parity (`worker.ts`: "the server's own
/// heartbeat still closes the link of a worker that stalls 30 s"): a
/// worker that has not heartbeaten for this long is declared crashed and
/// cleaned up (D34). Overridable: `PI_RUST_WORKER_STALL_MS`.
pub const DEFAULT_STALL: Duration = Duration::from_secs(30);

/// The idle timeout — p4 parity (`server.ts` `IDLE_MS = 5 * 60_000`): a
/// worker with no session activity for this long is stopped. 5 minutes
/// is p4's default worker-idle value; lean E7S4 keeps it verbatim (the
/// worker's activity surface is the session-event set until E7S5's run
/// trigger lands). Overridable: `PI_RUST_WORKER_IDLE_MS`.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(300);

/// The server-silence tolerance — p4 parity (`worker.ts`
/// `SERVER_SILENCE_MS = 300_000`): the WORKER closes its link and exits
/// when the server stays silent past this (the worker's own heartbeat
/// gets no answer). Read by [`crate::worker`]; declared here so one
/// module owns every worker-timing number. Overridable:
/// `PI_RUST_WORKER_SERVER_SILENCE_MS`.
pub const DEFAULT_SERVER_SILENCE: Duration = Duration::from_secs(300);

/// The bounded-close budget — p4 parity (`worker.ts`
/// `FORCED_EXIT_MS = 3000`): the worker's close (store, then lock) gets
/// this long; a close that fails or outlasts it exits non-zero. A
/// constant, not a knob (p4's too — the number IS the contract).
pub const FORCED_EXIT: Duration = Duration::from_secs(3);

/// The sweeper's cycle (the registry's polling cadence): 250 ms — child
/// exits are reaped within a cycle, stall/idle decisions are made every
/// cycle. Not a p4 number (p4 is event-driven); the lean poll bound.
pub const SWEEP_CYCLE: Duration = Duration::from_millis(250);

/// The worker-timing knobs (see the module docs for the env contract).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerKnobs {
    /// The worker's heartbeat interval (worker-side; the server also
    /// uses it as the heartbeat-answer latency bound when logging).
    pub heartbeat: Duration,
    /// The stall timeout (server-side crash detection, D34).
    pub stall: Duration,
    /// The idle timeout (server-side idle-stop, D33).
    pub idle: Duration,
    /// The worker's server-silence tolerance (worker-side link close).
    pub server_silence: Duration,
}

impl Default for WorkerKnobs {
    fn default() -> Self {
        WorkerKnobs {
            heartbeat: DEFAULT_HEARTBEAT,
            stall: DEFAULT_STALL,
            idle: DEFAULT_IDLE,
            server_silence: DEFAULT_SERVER_SILENCE,
        }
    }
}

impl WorkerKnobs {
    /// The knobs from the process env (the four `PI_RUST_WORKER_*_MS`
    /// vars; a missing/invalid/unparseable value takes the default —
    /// the knobs are test/dev conveniences, a typo must not brick the
    /// daemon). Pure parsing lives in [`duration_ms_env`] so the
    /// fallback rule is unit-tested without touching process env.
    pub fn from_env() -> Self {
        WorkerKnobs {
            heartbeat: duration_ms_env(
                "PI_RUST_WORKER_HEARTBEAT_MS",
                duration_ms_env_raw("PI_RUST_WORKER_HEARTBEAT_MS"),
                DEFAULT_HEARTBEAT,
            ),
            stall: duration_ms_env(
                "PI_RUST_WORKER_STALL_MS",
                duration_ms_env_raw("PI_RUST_WORKER_STALL_MS"),
                DEFAULT_STALL,
            ),
            idle: duration_ms_env(
                "PI_RUST_WORKER_IDLE_MS",
                duration_ms_env_raw("PI_RUST_WORKER_IDLE_MS"),
                DEFAULT_IDLE,
            ),
            server_silence: duration_ms_env(
                "PI_RUST_WORKER_SERVER_SILENCE_MS",
                duration_ms_env_raw("PI_RUST_WORKER_SERVER_SILENCE_MS"),
                DEFAULT_SERVER_SILENCE,
            ),
        }
    }
}

/// The raw env value of a `PI_RUST_WORKER_*_MS` var (crate-visible so
/// the worker side and the tests read it through one path).
pub(crate) fn duration_ms_env_raw(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// One `PI_RUST_WORKER_*_MS` value as a duration: `Some(value)` parses
/// as milliseconds (zero allowed — a zero knob means "immediate");
/// anything else (missing, blank, non-numeric, negative) takes `default`
/// and logs a corelog line (a typo is visible, never silent-bricking).
fn duration_ms_env(name: &str, raw: Option<String>, default: Duration) -> Duration {
    match raw {
        None => default,
        Some(v) => match v.trim().parse::<u64>() {
            Ok(ms) => Duration::from_millis(ms),
            Err(_) => {
                corelog::line(&format!(
                    "[core] server: {name}={v:?} is no number of milliseconds — using the default {default:?}"
                ));
                default
            }
        },
    }
}

// ── the session-id rule (the trust boundary) ─────────────────────────────

/// p4's `SESSION_ID` regex (`worker-process.ts`: "A session's id as the
/// things store makes it (a UUID; a test's short name): one path
/// segment, never `.` or `..`"), as a hand rule (no `regex` dep): the
/// id is a trust boundary — it names the session's lock-file path
/// segment, so `..`/`/`/`\` never pass.
pub fn valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let mut chars = bytes.iter();
    let Some(first) = chars.next() else {
        return false; // empty
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    if bytes.len() > 128 {
        return false; // the regex's {0,127} tail
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// The session's process-lock path: `<data-dir>/workers/<session>.lock`
/// (the p4 `processLock` analogue — [`WorkerLock`]; the session id is
/// validated before it ever reaches this path's caller).
pub fn worker_lock_path(data_dir: &Path, session: &str) -> PathBuf {
    data_dir.join("workers").join(format!("{session}.lock"))
}

// ── the process lock (p4 processLock — kernel-held, raw ABI) ─────────────

/// The session's process lock, held for the worker's whole life: the
/// kernel releases it at ANY process exit (even SIGKILL), so a crashed
/// worker's lock never outlives it and the session's next worker takes
/// it at once (p4: the wait is for "a previous worker that still closes
/// it" — the kernel does exactly that accounting). POSIX `flock(2)` +
/// Windows `CreateFileW` (share mode 0) — both raw ABI (the E7S3 rule:
/// no `libc`/`windows-sys` crate); the lock FILE stays on disk (an
/// inode nobody holds is just a file — E7S6's layout may revisit).
#[derive(Debug)]
pub struct WorkerLock {
    #[cfg(unix)]
    file: std::fs::File,
    #[cfg(windows)]
    handle: isize,
}

#[cfg(unix)]
mod lock_abi {
    //! `flock(2)` — raw ABI (the E7S3 rule). The operation values are
    //! stable across Linux/macOS/BSD (`sys/file.h`: LOCK_SH 1, LOCK_EX
    //! 2, LOCK_UN 8, LOCK_NB 4); any non-zero return reads as "not
    //! acquired" (EWOULDBLOCK differs — Linux 11, macOS 35 — and EINTR
    //! just retries; the bounded wait is the policy).
    use std::os::raw::c_int;

    extern "C" {
        pub fn flock(fd: c_int, operation: c_int) -> c_int;
    }

    pub const LOCK_EX: c_int = 2;
    pub const LOCK_NB: c_int = 4;
    pub const LOCK_UN: c_int = 8;
}

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;

#[cfg(unix)]
impl WorkerLock {
    /// Takes the session's lock within `wait` (50 ms retries; p4's wait
    /// is bounded by the runner's start timeout — the failure message
    /// names the lock, p4's shape). The file carries the holder's pid
    /// (diagnostics — the KERNEL holds the lock, not the file content).
    pub fn acquire(data_dir: &Path, session: &str, wait: Duration) -> Result<Self> {
        if !valid_session_id(session) {
            bail!("the session id {session:?} is no valid session id (the lock path is a trust boundary)");
        }
        let dir = data_dir.join("workers");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating the workers dir {}", dir.display()))?;
        let path = worker_lock_path(data_dir, session);
        let deadline = Instant::now() + wait;
        loop {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                // Explicitly no truncate (the lint's ask): a blocked
                // taker must not touch the HOLDER's diagnostics line —
                // the pid is written only after the lock is taken.
                .truncate(false)
                .mode(0o600)
                .open(&path)
                .with_context(|| format!("opening the session lock {}", path.display()))?;
            let fd = std::os::unix::io::AsRawFd::as_raw_fd(&file);
            // SAFETY: flock on an open fd we own; the operation values
            // and the "non-zero = not acquired" reading are documented
            // at the declaration (lock_abi).
            let rc = unsafe { lock_abi::flock(fd, lock_abi::LOCK_EX | lock_abi::LOCK_NB) };
            if rc == 0 {
                // The pid line (diagnostics — the KERNEL holds the
                // lock, not the file content): rewrite it now that the
                // lock is ours.
                let _ = file.set_len(0);
                let _ =
                    std::io::Write::write_fmt(&mut &file, format_args!("{}\n", std::process::id()));
                return Ok(WorkerLock { file });
            }
            if Instant::now() >= deadline {
                bail!(
                    "the session's previous worker still holds the session's lock (it has not \
                     exited) — waited {wait:?} for {}",
                    path.display()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(not(unix))]
impl WorkerLock {
    /// The Windows twin (raw ABI `CreateFileW`, share mode 0 — the
    /// kernel releases the handle at ANY process exit, so the semantics
    /// match the POSIX `flock` path exactly). The pid diagnostics line
    /// is POSIX-only here (the handle is not a `std::fs::File`); the
    /// lock itself is the whole point. CI (windows) is the runtime gate.
    pub fn acquire(data_dir: &Path, session: &str, wait: Duration) -> Result<Self> {
        if !valid_session_id(session) {
            bail!("the session id {session:?} is no valid session id (the lock path is a trust boundary)");
        }
        let dir = data_dir.join("workers");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating the workers dir {}", dir.display()))?;
        let path = worker_lock_path(data_dir, session);
        let deadline = Instant::now() + wait;
        loop {
            match winlock::create_exclusive(&path) {
                Ok(handle) => return Ok(WorkerLock { handle }),
                Err(()) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(()) => {
                    bail!(
                        "the session's previous worker still holds the session's lock (it has not \
                         exited) — waited {wait:?} for {}",
                        path.display()
                    );
                }
            }
        }
    }
}

#[cfg(windows)]
mod winlock {
    //! `CreateFileW` with share mode 0 — raw ABI (the E7S3 rule; no
    //! `windows-sys`). A second opener gets ERROR_SHARING_VIOLATION
    //! (any failure reads as "not acquired" — the bounded wait is the
    //! policy); the kernel releases the handle at process exit (even a
    //! hard kill). `Kernel32` is linked by std already.
    use std::os::raw::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_ALWAYS: u32 = 4;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[link(name = "Kernel32")]
    extern "C" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *const c_void,
        ) -> isize;
        fn CloseHandle(h_object: isize) -> i32;
    }

    /// The exclusive handle (share mode 0); `Err(())` = held elsewhere
    /// (or an open failure — both read as "not acquired").
    pub fn create_exclusive(path: &Path) -> Result<isize, ()> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0); // NUL-terminated
                      // SAFETY: the wide buffer outlives the call; Kernel32's
                      // CreateFileW per its contract (share 0 = exclusive).
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle == 0 {
            return Err(());
        }
        Ok(handle)
    }

    /// Releases the handle (idempotent by handle value — `Drop` runs
    /// it once; a double close of a dead handle fails harmlessly).
    pub fn close(handle: isize) {
        // SAFETY: the handle came from CreateFileW and is closed once
        // (WorkerLock::drop).
        unsafe {
            CloseHandle(handle);
        }
    }
}

#[cfg(unix)]
impl Drop for WorkerLock {
    fn drop(&mut self) {
        // Release the flock explicitly (the fd's close would too — the
        // explicit unlock makes the release order visible: p4's "a
        // previous worker that still closes it finishes first").
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&self.file);
        // SAFETY: flock on our own still-open fd (the File outlives the
        // call — it is dropped after this).
        let _ = unsafe { lock_abi::flock(fd, lock_abi::LOCK_UN) };
    }
}

#[cfg(windows)]
impl Drop for WorkerLock {
    fn drop(&mut self) {
        winlock::close(self.handle);
    }
}

// ── the registry (the current-workers + runner analogue) ─────────────────

/// A worker's tracked status (the runner's `WorkerState` shape, lean).
#[derive(Debug, Clone, PartialEq)]
pub enum WorkerStatus {
    /// Spawned; has not said `worker.hello` yet (booting).
    Starting,
    /// Said hello (and heartbeats keep it so).
    Running,
    /// Asked to stop (idle or shutdown); the worker is closing.
    Stopping,
    /// Said `worker.stop` (or exited 0) — clean.
    Stopped { reason: String },
    /// Crashed: a crash report, a non-zero/signal exit, or a stalled
    /// heartbeat (D34 — cleaned up; the record is removed by the
    /// sweeper, this status is the transition's marker).
    Failed { reason: String },
}

impl WorkerStatus {
    /// The wire spelling (the status payload).
    pub fn as_str(&self) -> &'static str {
        match self {
            WorkerStatus::Starting => "starting",
            WorkerStatus::Running => "running",
            WorkerStatus::Stopping => "stopping",
            WorkerStatus::Stopped { .. } => "stopped",
            WorkerStatus::Failed { .. } => "failed",
        }
    }

    /// Whether the worker still occupies its session (a spawn for the
    /// session is refused while it does — p4: "a session runs one
    /// worker at a time").
    pub fn is_live(&self) -> bool {
        matches!(
            self,
            WorkerStatus::Starting | WorkerStatus::Running | WorkerStatus::Stopping
        )
    }
}

/// One tracked worker (the registry's entry).
struct Entry {
    session: String,
    pid: u32,
    incarnation: u64,
    /// The spawned child (reaped by the sweeper; `None` once reaped or
    /// never spawned — the unit tests insert childless entries).
    child: Option<Child>,
    status: WorkerStatus,
    /// The last `worker.heartbeat` (LIVENESS — the stall clock).
    last_heartbeat: Instant,
    /// The last session ACTIVITY (`worker.hello`/`worker.event` — the
    /// idle clock; heartbeats never refresh it: p4's idle is "no active
    /// session run", not "no heartbeat").
    last_activity: Instant,
    /// The stop directive is armed (the next heartbeat answer says so).
    stop_requested: bool,
}

/// The refusal rule of [`WorkerRegistry::spawn`] (the pure half — the
/// unit tests prove it without spawning processes): `Some(message)`
/// when the session must NOT be spawned (a live worker — p4: one
/// worker at a time), `None` when it may (absent or a terminal record —
/// the terminal record is replaced, and [`WorkerRegistry::spawn`] kills
/// and reaps its live child first — fix-round-1 #4: dropping the
/// `Child` un-reaped left a zombie the server never reaps + an
/// unkillable worker holding the session's lock).
fn spawn_refusal(workers: &HashMap<String, Entry>, session: &str) -> Option<String> {
    match workers.get(session) {
        Some(entry) if entry.status.is_live() => Some(format!(
            "a worker already runs for session {session} (pid {}, incarnation {}) — one worker \
             per session (p4); wait for its stop or kill it",
            entry.pid, entry.incarnation
        )),
        _ => None,
    }
}

/// The spawned worker's identity (the `worker.spawn` answer).
#[derive(Debug, Clone)]
pub struct Spawned {
    /// The session id.
    pub session: String,
    /// The worker process's pid.
    pub pid: u32,
    /// The incarnation number (per server process — an identity).
    pub incarnation: u64,
}

/// The replacement reap's grace (fix-round-1 #4): a terminal record's
/// live child is SIGKILLed + reaped before the record is replaced —
/// 500 ms is cycles of margin over the ~ms a SIGKILL'd child takes to
/// die + be reaped; a child that outlives it (unkillable — a kernel
/// edge, e.g. an uninterruptible sleep) is logged and dropped
/// un-reaped rather than stalling every spawn.
const REPLACEMENT_REAP_GRACE: Duration = Duration::from_millis(500);

/// Kill + bounded-wait-reap the child of a record being REPLACED
/// (fix-round-1 #4): `Child`'s Drop neither kills nor waits, so dropping
/// a terminal record whose child is still live (the worker said
/// `worker.stop` and is inside its bounded close — up to
/// [`FORCED_EXIT`] — or a stall-kill is landing) leaves a ZOMBIE the
/// server never reaps AND an untracked worker holding the session's
/// lock (unkillable by the server — a restart-style control loop hits
/// the window on every restart). The record is terminal anyway — the
/// replacement supersedes its remaining close — so the kill costs
/// nothing the contract owed (the stop already happened; the store's
/// writes are synchronous appends). Returns the exit status when the
/// child was reaped within `grace`.
fn kill_and_reap(child: &mut Child, grace: Duration) -> Option<std::process::ExitStatus> {
    let _ = child.kill();
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => return None,
        }
    }
}

/// The heartbeat answer (the server's directive to the worker).
#[derive(Debug, Clone)]
pub struct Heartbeat {
    /// Whether the worker must stop (idle-stop or server shutdown).
    pub stop: bool,
    /// The reason the stop was asked (when `stop`).
    pub reason: Option<String>,
}

/// The server-side worker registry: one entry per session with a
/// spawned worker (p4 `CurrentWorkers` + the runner's queue state,
/// lean). Every method takes `&self` (the inner map is a `Mutex` — the
/// channel handler runs on connection threads, the sweeper on its own).
pub struct WorkerRegistry {
    inner: Mutex<HashMap<String, Entry>>,
    /// The per-server-process incarnation counter (an identity, not an
    /// order — a restart resets it; p4's process-clock incarnations are
    /// equally per-process).
    next_incarnation: AtomicU64,
    data_dir: PathBuf,
    agent_dir: PathBuf,
    knobs: WorkerKnobs,
    /// The binary the workers are spawned from (this process's exe —
    /// the hidden `__worker` mode, D31).
    exe: PathBuf,
}

impl WorkerRegistry {
    /// A registry over the data/agent dirs with the env knobs.
    pub fn new(data_dir: PathBuf, agent_dir: PathBuf, knobs: WorkerKnobs) -> Self {
        WorkerRegistry {
            inner: Mutex::new(HashMap::new()),
            next_incarnation: AtomicU64::new(1),
            data_dir,
            agent_dir,
            knobs,
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("pi-rust")),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Spawns session `session`'s worker (the hidden `__worker` mode of
    /// THIS binary, D31): refuses while the session already has a live
    /// worker (p4: one worker at a time — the wait-for-previous-exit
    /// queue is E7S5's control-CLI concern), else spawns, tracks and
    /// returns the identity. A terminal record whose child is still
    /// live (the worker's bounded close still running) is killed +
    /// reaped first (fix-round-1 #4). The child's stdio is null (its
    /// crash report rides the channel — `worker.crash`; a piped stderr
    /// no one reads would eventually deadlock it).
    pub fn spawn(&self, session: &str) -> Result<Spawned> {
        if !valid_session_id(session) {
            bail!("worker.spawn: {session:?} is no valid session id");
        }
        // The registry lock is held ACROSS the spawn (a ~ms critical
        // section): two concurrent spawns of one session would each
        // pass the refusal rule and leak the first child (the second
        // insert overwrites its record) — the lock closes that race.
        // p4's per-session queue is the event-driven equivalent; the
        // lean hold is documented in the report.
        let mut workers = self.lock();
        if let Some(message) = spawn_refusal(&workers, session) {
            bail!("{message}");
        }
        // Fix-round-1 #4: the record at this point is TERMINAL (a live
        // one refused above) — but its child may still be LIVE (the
        // worker inside its bounded close; the sweeper's reap is a
        // cycle away). Replacing the record would drop the `Child`
        // un-reaped: a zombie the server never reaps + an untracked
        // worker holding the session's lock. Kill + bounded-wait-reap
        // it FIRST — the kernel releases its flock at the kill, so the
        // replacement worker takes the lock at once (the restart-style
        // control loop's window, closed).
        if let Some(old) = workers.get_mut(session) {
            if let Some(mut child) = old.child.take() {
                let pid = old.pid;
                match kill_and_reap(&mut child, REPLACEMENT_REAP_GRACE) {
                    Some(status) => corelog::line(&format!(
                        "[core] server: replaced the closing worker of session {session} (pid {pid}, {status})"
                    )),
                    None => corelog::line(&format!(
                        "[core] server: replaced the worker of session {session} (pid {pid}) — its child did not reap within {REPLACEMENT_REAP_GRACE:?} (an unkillable edge — dropped un-reaped)"
                    )),
                }
            }
        }
        let incarnation = self.next_incarnation.fetch_add(1, Ordering::SeqCst);
        let child = Command::new(&self.exe)
            .arg("__worker")
            .args(["--session", session])
            .args(["--data-dir"])
            .arg(&self.data_dir)
            .args(["--agent-dir"])
            .arg(&self.agent_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawning the worker of session {session}"))?;
        let pid = child.id();
        corelog::line(&format!(
            "[core] server: spawned worker for session {session} (pid {pid}, incarnation {incarnation})"
        ));
        let now = Instant::now();
        workers.insert(
            session.to_string(),
            Entry {
                session: session.to_string(),
                pid,
                incarnation,
                child: Some(child),
                status: WorkerStatus::Starting,
                last_heartbeat: now,
                last_activity: now,
                stop_requested: false,
            },
        );
        Ok(Spawned {
            session: session.to_string(),
            pid,
            incarnation,
        })
    }

    /// `worker.hello`: the spawned worker announced itself. The pid
    /// must match its record (a stale/orphan worker's hello — e.g. the
    /// server restarted — is refused: it exits, p4's route-refusal
    /// shape). Returns the incarnation.
    pub fn hello(&self, session: &str, pid: u32) -> Result<u64> {
        let mut workers = self.lock();
        let entry = workers
            .get_mut(session)
            .with_context(|| format!("no worker was spawned for session {session}"))?;
        if entry.pid != pid {
            bail!(
                "the hello of pid {pid} does not match session {session}'s worker (pid {}) — \
                 a stale worker (the server restarted?): exit",
                entry.pid
            );
        }
        if entry.status == WorkerStatus::Starting {
            entry.status = WorkerStatus::Running;
        }
        entry.last_activity = Instant::now();
        Ok(entry.incarnation)
    }

    /// `worker.heartbeat`: liveness + the server's directive. The pid
    /// must match (as [`WorkerRegistry::hello`]). The answer: stop when
    /// a stop was requested (idle or shutdown); the reason names it.
    pub fn heartbeat(&self, session: &str, pid: u32) -> Result<Heartbeat> {
        let mut workers = self.lock();
        let entry = workers
            .get_mut(session)
            .with_context(|| format!("no worker was spawned for session {session}"))?;
        if entry.pid != pid {
            bail!(
                "the heartbeat of pid {pid} does not match session {session}'s worker (pid {})",
                entry.pid
            );
        }
        let now = Instant::now();
        entry.last_heartbeat = now;
        // LIVENESS only: a stalled-Starting worker (never said hello)
        // heartbeating into its record is live — promote it.
        if entry.status == WorkerStatus::Starting {
            entry.status = WorkerStatus::Running;
        }
        if entry.stop_requested || entry.status == WorkerStatus::Stopping {
            return Ok(Heartbeat {
                stop: true,
                reason: Some("the server asked this worker to stop".to_string()),
            });
        }
        // Idle-stop decision, made here too (not only by the sweeper):
        // a heartbeat is the worker's proof it is alive — the moment it
        // arrives, an over-idle worker is told (no sweeper-cycle delay
        // on the directive itself).
        if entry.status == WorkerStatus::Running
            && now.saturating_duration_since(entry.last_activity) > self.knobs.idle
        {
            entry.stop_requested = true;
            corelog::line(&format!(
                "[core] server: worker of session {session} (pid {pid}) is idle — stopping it"
            ));
            return Ok(Heartbeat {
                stop: true,
                reason: Some(format!(
                    "idle for more than {:?} (no session activity)",
                    self.knobs.idle
                )),
            });
        }
        Ok(Heartbeat {
            stop: false,
            reason: None,
        })
    }

    /// `worker.event`: a session event (ready/stopping/...) — session
    /// ACTIVITY (the idle clock resets) + a corelog line. Unknown event
    /// names are accepted (the event set grows with E7S5's runs).
    pub fn event(
        &self,
        session: &str,
        pid: u32,
        event: &str,
        detail: Option<&Value>,
    ) -> Result<()> {
        let mut workers = self.lock();
        let entry = workers
            .get_mut(session)
            .with_context(|| format!("no worker was spawned for session {session}"))?;
        if entry.pid != pid {
            bail!(
                "the event of pid {pid} does not match session {session}'s worker (pid {})",
                entry.pid
            );
        }
        entry.last_activity = Instant::now();
        if event == "stopping" && entry.status == WorkerStatus::Running {
            entry.status = WorkerStatus::Stopping;
        }
        let detail = detail.map(|d| format!(" — {d}")).unwrap_or_default();
        corelog::line(&format!(
            "[core] server: worker of session {session} (pid {pid}): {event}{detail}"
        ));
        Ok(())
    }

    /// `worker.stop`: the worker said it is closing (its bounded-close
    /// path sent this before exiting). The record goes terminal; the
    /// sweeper removes it (and reaps the child if it has not exited
    /// yet — the grace is the worker's own `FORCED_EXIT`).
    pub fn closed(&self, session: &str, pid: u32, reason: &str) -> Result<()> {
        let mut workers = self.lock();
        let entry = workers
            .get_mut(session)
            .with_context(|| format!("no worker was spawned for session {session}"))?;
        if entry.pid != pid {
            bail!(
                "the stop of pid {pid} does not match session {session}'s worker (pid {})",
                entry.pid
            );
        }
        entry.status = WorkerStatus::Stopped {
            reason: reason.to_string(),
        };
        entry.stop_requested = false;
        corelog::line(&format!(
            "[core] server: worker of session {session} (pid {pid}) stopped ({reason})"
        ));
        Ok(())
    }

    /// `worker.crash`: the worker REPORTED its own crash (its panic
    /// hook — the fast path of D34's detection). The record goes
    /// terminal-failed; the sweeper removes it + kills the child (a
    /// panicking worker may still be unwinding).
    pub fn crash(&self, session: &str, pid: u32, error: &str) -> Result<()> {
        let mut workers = self.lock();
        let entry = workers
            .get_mut(session)
            .with_context(|| format!("no worker was spawned for session {session}"))?;
        if entry.pid != pid {
            bail!(
                "the crash report of pid {pid} does not match session {session}'s worker (pid {})",
                entry.pid
            );
        }
        if !matches!(entry.status, WorkerStatus::Failed { .. }) {
            entry.status = WorkerStatus::Failed {
                reason: error.to_string(),
            };
            corelog::line(&format!(
                "[core] server: worker of session {session} (pid {pid}) CRASHED (reported): \
                 {error} — the server keeps serving"
            ));
        }
        Ok(())
    }

    /// One sweep (the sweeper thread's cycle): reap exited children +
    /// finalize their records, detect stalled workers (kill + fail),
    /// arm idle stops, and REMOVE terminal records (D34's cleanup — a
    /// crash leaves no record; the corelog line above is the trace).
    pub fn sweep(&self) {
        let now = Instant::now();
        let stall = self.knobs.stall;
        let idle = self.knobs.idle;
        let mut workers = self.lock();
        let mut remove: Vec<String> = Vec::new();
        for (session, entry) in workers.iter_mut() {
            // (1) The child exited (if any): reap + finalize.
            if let Some(child) = entry.child.as_mut() {
                match child.try_wait() {
                    Ok(None) => {} // still alive
                    Ok(Some(status)) => {
                        entry.child = None;
                        let clean = status.success();
                        let reason = if clean {
                            "exited 0".to_string()
                        } else {
                            format!("exited with {status:?} — a crash (D34)")
                        };
                        entry.status = if clean {
                            WorkerStatus::Stopped { reason }
                        } else {
                            WorkerStatus::Failed { reason }
                        };
                        if !clean {
                            corelog::line(&format!(
                                "[core] server: worker of session {session} (pid {pid}) crashed — \
                                 cleaned up; the server keeps serving",
                                pid = entry.pid
                            ));
                        }
                    }
                    Err(_) => {} // a wait error: retry next cycle
                }
            }
            // (2) Stall (live records only): no heartbeat past the stall
            //     timeout = crashed or stalled (D34) — kill + fail (the
            //     sweeper reaps the kill next cycle).
            // (3) Idle (live records only): no session activity past the
            //     idle timeout = stop directive armed (the heartbeat
            //     answer carries it) — checked only when not stalled.
            if entry.status.is_live() {
                if now.saturating_duration_since(entry.last_heartbeat) > stall {
                    if let Some(child) = entry.child.as_mut() {
                        let _ = child.kill();
                    }
                    entry.status = WorkerStatus::Failed {
                        reason: format!(
                            "no heartbeat for more than {stall:?} — stalled or crashed"
                        ),
                    };
                    corelog::line(&format!(
                        "[core] server: worker of session {session} (pid {pid}) stalled (no heartbeat \
                         for more than {stall:?}) — cleaned up; the server keeps serving",
                        pid = entry.pid
                    ));
                } else if entry.status == WorkerStatus::Running
                    && !entry.stop_requested
                    && now.saturating_duration_since(entry.last_activity) > idle
                {
                    entry.stop_requested = true;
                    corelog::line(&format!(
                        "[core] server: worker of session {session} (pid {pid}) is idle — stopping it",
                        pid = entry.pid
                    ));
                }
            }
            // (4) Terminal records with no live child are REMOVED (D34's
            //     cleanup — a crash leaves no record; the corelog lines
            //     above are the trace). A terminal record whose child has
            //     NOT exited yet (the worker said `worker.stop` and is
            //     inside its bounded close, or a stall-kill is landing)
            //     waits one cycle — the reap above finalizes it.
            let terminal = matches!(
                entry.status,
                WorkerStatus::Stopped { .. } | WorkerStatus::Failed { .. }
            );
            if terminal && entry.child.is_none() {
                remove.push(session.clone());
            }
        }
        for session in remove {
            workers.remove(&session);
        }
    }

    /// The server's shutdown: every live child is killed (the lean
    /// equivalent of p4's runner close — the graceful worker-stop-on-
    /// server-close is a documented follow-up; a SUPERVISED shutdown
    /// reaches the workers anyway — they joined the serve process
    /// group and trap SIGTERM themselves, the E7S3 shape).
    pub fn shutdown(&self) {
        let mut workers = self.lock();
        for entry in workers.values_mut() {
            if entry.status.is_live() {
                if let Some(child) = entry.child.as_mut() {
                    let _ = child.kill();
                }
                entry.status = WorkerStatus::Stopping;
            }
        }
    }

    /// The `status` payload's `workers` field (the tracked workers —
    /// the E7S2 payload's additive field set; terminal records are
    /// removed by the sweeper, so what shows here is live).
    pub fn workers_payload(&self) -> Value {
        let workers = self.lock();
        let mut out: Vec<Value> = workers
            .values()
            .map(|e| {
                let mut v = json!({
                    "session": e.session,
                    "pid": e.pid,
                    "incarnation": e.incarnation,
                    "status": e.status.as_str(),
                });
                if let WorkerStatus::Stopped { reason } | WorkerStatus::Failed { reason } =
                    &e.status
                {
                    v["reason"] = json!(reason);
                }
                v
            })
            .collect();
        // Stable order for the payload (the map's order is not).
        out.sort_by(|a, b| {
            a["session"]
                .as_str()
                .unwrap_or("")
                .cmp(b["session"].as_str().unwrap_or(""))
        });
        Value::Array(out)
    }

    /// The live-worker count (the `status` payload's `worker_count`).
    pub fn worker_count(&self) -> usize {
        self.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(knobs: WorkerKnobs) -> WorkerRegistry {
        WorkerRegistry::new(
            PathBuf::from("/tmp/pi-e7s4-unit-data"),
            PathBuf::from("/tmp/pi-e7s4-unit-agent"),
            knobs,
        )
    }

    /// Insert a childless entry directly (the unit tests exercise the
    /// state machine without spawning processes — `mod tests` is the
    /// same module, the fields are visible).
    fn insert(
        reg: &WorkerRegistry,
        session: &str,
        pid: u32,
        status: WorkerStatus,
        heartbeat_age: Duration,
        activity_age: Duration,
    ) {
        let now = Instant::now();
        reg.lock().insert(
            session.to_string(),
            Entry {
                session: session.to_string(),
                pid,
                incarnation: 1,
                child: None,
                status,
                last_heartbeat: now.checked_sub(heartbeat_age).unwrap_or(now),
                last_activity: now.checked_sub(activity_age).unwrap_or(now),
                stop_requested: false,
            },
        );
    }

    #[test]
    fn the_session_id_rule_matches_the_p4_regex() {
        // p4's SESSION_ID: `^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$`.
        for ok in [
            "s1",
            "e7s4-session-a",
            "12345678-1234-1234-1234-123456789abc",
            "a_b-c",
            &"x".repeat(128),
        ] {
            assert!(valid_session_id(ok), "{ok:?} is a valid session id");
        }
        for bad in [
            "",
            "-lead",
            "_lead",
            "has space",
            "has/slash",
            "has\\backslash",
            "..",
            ".",
            "dot.in",
            &"x".repeat(129),
        ] {
            assert!(!valid_session_id(bad), "{bad:?} is NO valid session id");
        }
    }

    #[test]
    fn the_lock_path_is_under_the_workers_dir() {
        let p = worker_lock_path(Path::new("/data"), "s1");
        assert_eq!(p, Path::new("/data/workers/s1.lock"));
    }

    #[test]
    fn the_knob_parsing_takes_values_and_falls_back() {
        // The pure fallback rule (no process env touched).
        let d = duration_ms_env("X", Some("1500".to_string()), DEFAULT_IDLE);
        assert_eq!(d, Duration::from_millis(1500));
        let z = duration_ms_env("X", Some("0".to_string()), DEFAULT_IDLE);
        assert_eq!(z, Duration::ZERO, "zero is a value (an immediate knob)");
        let bad = duration_ms_env("X", Some("nope".to_string()), DEFAULT_IDLE);
        assert_eq!(bad, DEFAULT_IDLE, "a typo takes the default");
        let missing = duration_ms_env("X", None, DEFAULT_STALL);
        assert_eq!(missing, DEFAULT_STALL);
        let defaults = WorkerKnobs::default();
        assert_eq!(defaults.heartbeat, DEFAULT_HEARTBEAT);
        assert_eq!(defaults.stall, DEFAULT_STALL);
        assert_eq!(defaults.idle, DEFAULT_IDLE);
        assert_eq!(defaults.server_silence, DEFAULT_SERVER_SILENCE);
        assert_eq!(
            FORCED_EXIT,
            Duration::from_secs(3),
            "p4 FORCED_EXIT_MS parity"
        );
    }

    #[test]
    fn hello_and_heartbeat_match_the_pid_and_promote_starting() {
        let reg = registry(WorkerKnobs::default());
        insert(
            &reg,
            "s1",
            4242,
            WorkerStatus::Starting,
            Duration::ZERO,
            Duration::ZERO,
        );
        // A wrong pid is refused (a stale worker exits — p4's shape).
        let err = reg.hello("s1", 99).unwrap_err();
        assert!(format!("{err:#}").contains("stale"), "{err:#}");
        // The right pid: promoted to Running, the incarnation returned.
        assert_eq!(reg.hello("s1", 4242).unwrap(), 1);
        assert_eq!(reg.lock()["s1"].status, WorkerStatus::Running);
        // Heartbeats answer no-stop while fresh.
        let hb = reg.heartbeat("s1", 4242).unwrap();
        assert!(!hb.stop);
        // An unknown session is a typed error (the worker exits).
        assert!(reg.heartbeat("nope", 1).is_err());
    }

    #[test]
    fn a_stop_directive_rides_the_heartbeat_answer() {
        let reg = registry(WorkerKnobs::default());
        insert(
            &reg,
            "s1",
            1,
            WorkerStatus::Running,
            Duration::ZERO,
            Duration::ZERO,
        );
        // Arm it (the sweeper's idle path or the shutdown path does).
        reg.lock().get_mut("s1").unwrap().stop_requested = true;
        let hb = reg.heartbeat("s1", 1).unwrap();
        assert!(hb.stop, "the armed directive rides the answer");
        assert!(hb.reason.is_some());
    }

    #[test]
    fn an_idle_worker_is_told_at_its_heartbeat() {
        let knobs = WorkerKnobs {
            idle: Duration::from_millis(10),
            ..WorkerKnobs::default()
        };
        let reg = registry(knobs.clone());
        // Activity 1 s ago, idle knob 10 ms: the heartbeat itself arms
        // the stop (no sweeper-cycle delay on the directive).
        insert(
            &reg,
            "s1",
            1,
            WorkerStatus::Running,
            Duration::ZERO,
            Duration::from_secs(1),
        );
        let hb = reg.heartbeat("s1", 1).unwrap();
        assert!(hb.stop, "an over-idle worker is stopped");
        assert!(hb.reason.unwrap().contains("idle"));
        // The NEXT heartbeat keeps saying stop (the record is terminal-
        // bound only after the worker's `worker.stop`).
        let hb2 = reg.heartbeat("s1", 1).unwrap();
        assert!(hb2.stop);
        // Fresh activity resets the idle clock.
        let reg2 = registry(knobs);
        insert(
            &reg2,
            "s2",
            1,
            WorkerStatus::Running,
            Duration::ZERO,
            Duration::ZERO,
        );
        reg2.lock().get_mut("s2").unwrap().last_activity = Instant::now();
        assert!(!reg2.heartbeat("s2", 1).unwrap().stop);
    }

    #[test]
    fn the_sweeper_finalizes_exits_stalls_and_removes_terminals() {
        let knobs = WorkerKnobs {
            stall: Duration::from_millis(10),
            idle: Duration::from_secs(3600),
            ..WorkerKnobs::default()
        };
        let reg = registry(knobs);
        // (3) Stall: a heartbeat 1 s old with a 10 ms stall timeout =
        //     crashed/stalled — failed + the record is removed.
        insert(
            &reg,
            "stall",
            1,
            WorkerStatus::Running,
            Duration::from_secs(1),
            Duration::ZERO,
        );
        reg.sweep();
        assert!(
            reg.lock().get("stall").is_none(),
            "a stalled worker's record is cleaned up (D34)"
        );
        // (4) Idle: a Running worker with old ACTIVITY (fresh
        //     heartbeat) gets the stop directive armed.
        insert(
            &reg,
            "idle",
            2,
            WorkerStatus::Running,
            Duration::ZERO,
            Duration::from_secs(7200),
        );
        reg.sweep();
        assert!(reg.lock()["idle"].stop_requested);
        // Terminals are removed: a Stopped/Failed childless record.
        insert(
            &reg,
            "done",
            3,
            WorkerStatus::Stopped {
                reason: "test".into(),
            },
            Duration::ZERO,
            Duration::ZERO,
        );
        insert(
            &reg,
            "bad",
            4,
            WorkerStatus::Failed {
                reason: "test".into(),
            },
            Duration::ZERO,
            Duration::ZERO,
        );
        reg.sweep();
        let left = reg.lock();
        assert!(!left.contains_key("done"), "a stopped record is removed");
        assert!(
            !left.contains_key("bad"),
            "a failed record is removed (D34 cleanup)"
        );
        assert!(
            left.contains_key("idle"),
            "the armed-stop record stays (the worker still closes)"
        );
    }

    #[test]
    fn the_spawn_refusal_rule_is_one_worker_per_session() {
        let reg = registry(WorkerKnobs::default());
        // The refusal rule (the spawn path's pure half — spawning a
        // real process needs the real binary; the rule is what the
        // unit proves).
        insert(
            &reg,
            "s1",
            1,
            WorkerStatus::Running,
            Duration::ZERO,
            Duration::ZERO,
        );
        {
            let workers = reg.lock();
            let refusal = spawn_refusal(&workers, "s1");
            assert!(refusal.is_some(), "a live worker refuses a second spawn");
            assert!(refusal.unwrap().contains("already runs"));
        }
        // Every live status refuses; every terminal one is replaceable.
        for status in [
            WorkerStatus::Starting,
            WorkerStatus::Running,
            WorkerStatus::Stopping,
        ] {
            reg.lock().get_mut("s1").unwrap().status = status.clone();
            assert!(
                spawn_refusal(&reg.lock(), "s1").is_some(),
                "{status:?} is live"
            );
        }
        for status in [
            WorkerStatus::Stopped { reason: "t".into() },
            WorkerStatus::Failed { reason: "t".into() },
        ] {
            reg.lock().get_mut("s1").unwrap().status = status;
            assert!(
                spawn_refusal(&reg.lock(), "s1").is_none(),
                "terminal is replaceable"
            );
        }
        assert!(spawn_refusal(&reg.lock(), "absent").is_none());
    }

    #[test]
    fn the_status_payload_lists_the_live_workers() {
        let reg = registry(WorkerKnobs::default());
        insert(
            &reg,
            "b",
            2,
            WorkerStatus::Running,
            Duration::ZERO,
            Duration::ZERO,
        );
        insert(
            &reg,
            "a",
            1,
            WorkerStatus::Starting,
            Duration::ZERO,
            Duration::ZERO,
        );
        let payload = reg.workers_payload();
        let arr = payload.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        // Sorted by session (a stable payload).
        assert_eq!(arr[0]["session"], json!("a"));
        assert_eq!(arr[0]["status"], json!("starting"));
        assert_eq!(arr[1]["session"], json!("b"));
        assert_eq!(arr[1]["status"], json!("running"));
        assert_eq!(reg.worker_count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn the_worker_lock_is_exclusive_and_released_by_drop() {
        let dir = std::env::temp_dir().join(format!(
            "pi-e7s4-lock-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ));
        // First acquire: taken; the lock file exists under workers/.
        let lock = WorkerLock::acquire(&dir, "s1", Duration::from_secs(1)).unwrap();
        assert!(worker_lock_path(&dir, "s1").exists());
        // Second acquire (another fd, same process — flock is per-fd):
        // blocked within the wait, then the typed refusal naming the
        // lock (p4's "previous worker still holds" shape).
        let started = Instant::now();
        let err = WorkerLock::acquire(&dir, "s1", Duration::from_millis(200)).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("previous worker"), "{text}");
        assert!(
            text.contains("s1.lock"),
            "the refusal names the lock: {text}"
        );
        assert!(started.elapsed() >= Duration::from_millis(150));
        // Drop releases: the next acquire takes at once.
        drop(lock);
        let lock2 = WorkerLock::acquire(&dir, "s1", Duration::from_secs(1)).unwrap();
        drop(lock2);
        // An invalid session id never reaches the path (trust boundary).
        assert!(WorkerLock::acquire(&dir, "../escape", Duration::ZERO).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Signal-0 liveness probe (raw ABI — the E7S3 rule: no libc crate;
    /// the repo already carries raw `flock` above): `kill(pid, 0)`
    /// reports whether the pid EXISTS in the process table — a ZOMBIE
    /// included (the defect's trace is exactly a pid that keeps
    /// answering because nobody reaped it).
    #[cfg(unix)]
    fn pid_exists(pid: u32) -> bool {
        extern "C" {
            fn kill(pid: std::os::raw::c_int, sig: std::os::raw::c_int) -> std::os::raw::c_int;
        }
        // SAFETY: kill(pid, 0) — a bare liveness probe on a pid this
        // process spawned (signal 0 sends nothing).
        unsafe { kill(pid as std::os::raw::c_int, 0) == 0 }
    }

    #[cfg(unix)]
    #[test]
    fn the_replaced_terminal_records_child_is_killed_and_reaped() {
        // Fix-round-1 #4 regression (the helper half): a live child
        // being replaced must be KILLED + REAPED — `Child`'s Drop
        // neither kills nor waits, so an un-reaped replacement leaves a
        // zombie the server never reaps + an unkillable worker (the
        // finding). Pinned on a REAL child.
        let mut child = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let status = kill_and_reap(&mut child, Duration::from_secs(2))
            .expect("the live child is killed + reaped within the grace");
        // The status proves the KILL: `sleep 60` left alone exits 0 — a
        // signal death (SIGKILL) reads as not-success. (The reaped-ness
        // is the `Some(..)` itself — the `try_wait` reap is the waitpid
        // that released the pid; std caches it, so a second `wait()`
        // reads Ok, not ECHILD. The NO-ZOMBIE proof — the pid fully gone
        // from the process table, signal-0 finds nothing — is the
        // registry-level test below.)
        assert!(
            !status.success(),
            "the child was KILLED (a signal death), not a clean exit: {status:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_replaces_a_terminal_records_live_child_without_a_zombie() {
        // Fix-round-1 #4 regression (the spawn path): the finding's
        // exact window — a TERMINAL record whose child is STILL LIVE
        // (the worker said `worker.stop`, its bounded close is running,
        // the sweeper's reap is a cycle away). The pre-fix
        // `workers.insert` dropped the old `Child` un-reaped: a zombie
        // the server never reaps + an unkillable worker holding the
        // session's lock. Pinned on the REAL spawn path with a fake
        // "worker" exe (a script that sleeps — the registry spawns
        // whatever `exe` names; the fields are visible in-module).
        let dir = std::env::temp_dir().join(format!(
            "pi-e7s4-reap-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-worker");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 60\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut reg = registry(WorkerKnobs::default());
        reg.exe = script; // the fake "worker" binary (ignores its args)
                          // The first spawn: a Starting record with a live child.
        let first = reg.spawn("s1").expect("the first spawn");
        let old_pid = first.pid;
        // The record goes terminal WHILE its child is still live — the
        // finding's window (the worker's `worker.stop` landed; its
        // close is still running; no sweeper runs here to reap).
        reg.lock().get_mut("s1").unwrap().status = WorkerStatus::Stopped {
            reason: "the test said stop".into(),
        };
        // The replacement spawn (the restart flow): must succeed —
        // killing + reaping the old child on the way (a terminal record
        // is replaceable; the refusal rule passes).
        let second = reg.spawn("s1").expect("the replacement spawn");
        assert_ne!(second.pid, old_pid, "the replacement is a NEW process");
        // The old worker is GONE and REAPED: signal-0 finds no process
        // — a zombie keeps answering it forever (the defect's trace).
        let deadline = Instant::now() + Duration::from_secs(5);
        while pid_exists(old_pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !pid_exists(old_pid),
            "the replaced worker (pid {old_pid}) is a ZOMBIE — spawn must kill + reap its child"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_lock_of_a_dead_holder_is_taken_over_by_the_kernel() {
        // The p4 processLock semantics without the stale-file problem:
        // the KERNEL holds the lock — a holder that dies (here: the fd
        // closes, as a process exit does) releases it at once, with no
        // age threshold and no pid liveness check.
        let dir = std::env::temp_dir().join(format!(
            "pi-e7s4-dead-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ));
        {
            let _lock = WorkerLock::acquire(&dir, "s1", Duration::from_secs(1)).unwrap();
            // Dropped at the end of this scope — as a worker's exit is.
        }
        // The lock file REMAINS on disk (the inode nobody holds) — and
        // the next worker takes it at once: the kernel, not the file,
        // is the lock (documented: E7S6's layout may revisit the file).
        assert!(worker_lock_path(&dir, "s1").exists());
        let lock = WorkerLock::acquire(&dir, "s1", Duration::from_millis(100)).unwrap();
        drop(lock);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
