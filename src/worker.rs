//! E7S4 — the hidden `__worker` mode: one session's worker process
//! (D26a fork topology, D31/D32 open — assumed defaults (a)/(a),
//! [docs/decisions-open.md](../docs/decisions-open.md)).
//!
//! **What it is:** the same `pi-rust` binary spawned in a hidden
//! internal mode (`pi-rust __worker --session <id> --data-dir <dir>`) —
//! NOT a POSIX `fork()` (unsafe in a multithreaded Rust process) and not
//! an in-process task (D26a wants the separate-process crash boundary).
//! The mode boots the agent runtime's session handle for ONE session
//! ([`crate::session`] — the JSONL v3 store, D26b; the same store code
//! the CLI/TUI runs on), connects to the server over the E7S1 channel
//! ([`crate::server::ChannelClient`] — D32: the worker is a client of
//! the SAME `server.sock`, worker-control messages extend the channel,
//! no second socket), heartbeats, answers the server's stop directive,
//! and closes bounded (p4's `FORCED_EXIT_MS = 3000` parity). Hidden
//! from `--help` (internal — the user-facing control CLI is E7S5).
//!
//! **The p4 shape this mirrors** (`worker.ts`, lean rust-native per
//! D24 — NOT a 1:1 port):
//!
//! | p4 (`worker.ts`)                    | here                                          |
//! |-------------------------------------|-----------------------------------------------|
//! | `processLock` before opening store  | [`WorkerLock`](crate::server::worker::WorkerLock) (kernel-held, raw ABI) FIRST, then [`boot_session`] |
//! | `ipcLink` to the server             | the E7S1 `ChannelClient` on `server.sock`     |
//! | `SERVER_SILENCE_MS = 300_000`       | `WorkerKnobs::server_silence` (same default)  |
//! | heartbeat link close                | the heartbeat loop's failure sampling + the server-gone probe + the resync (fix-round-1 #1/#2: ANY connection-level `request` error drops the client, reconnects and re-`worker.hello`s — a fresh buffer kills the desync; a refused re-hello is the stale-worker exit) |
//! | `FORCED_EXIT_MS = 3000`, exit non-zero on a failed/slow close | [`bounded_close`] — same number, same exit codes |
//! | `shutdown` on link/signal           | the stop flag (SIGINT/SIGTERM/ctrl-c) + the server's stop directive |
//! | `fatal` → exit 1                    | the panic hook: crash report (`worker.crash`) + exit 1 |
//! | the plugin runtime's load/reload    | NOT here — the session-event set (`ready`/`stopping`) marks the lifecycle; the run trigger + plugin surface land with E7S5/E7S6 (documented deviation) |
//!
//! **The session-event set (lean):** the worker says `ready` after its
//! hello and `stopping`/`worker.stop` on its way out; `worker.event`
//! is open-ended (the set grows with E7S5's run trigger — a worker that
//! RUNS turns emits the run events then). E7S4's worker boots the
//! session runtime and lives the lifecycle; wiring the full agent loop
//! (`Core`, model drivers, tools) into a worker run is the E7S5/E7S6
//! follow-up the control CLI's run trigger needs — documented in the
//! report (the p4 worker's own content is plugin hosting; pi-rust's
//! equivalent — the agent runtime — is reused through `session.rs`
//! here and grows its run surface with E7S5).
//!
//! **Exit codes (the repo convention + p4 parity):** 0 clean (stopped
//! by the server, idle, a signal, or a gone server — the close settled);
//! 1 a boot failure, a refused hello — the initial one or a re-hello
//! after a reconnect (a stale worker — the server restarted), a failed
//! or slow close (`FORCED_EXIT`), or a crash (the panic hook). The supervisor never restarts a worker (the SERVER
//! respawns it on the session's next use — E7S5's surface); a worker's
//! exit is the server's business (D34).

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::corelog;
use crate::server::framing::Request;
use crate::server::worker::{valid_session_id, WorkerKnobs, WorkerLock, FORCED_EXIT};
use crate::server::{socket_path, ChannelClient};
use crate::session::Session;

/// The hidden mode's own help (`pi-rust __worker --help` — internal;
/// the main `--help` does NOT name the mode, D31).
const WORKER_HELP: &str = "\
Usage: pi-rust __worker [options]   (internal — E7S4 worker mode, not user-facing)

Run one session's worker process (E7S4, D26a): boot the agent runtime's
session handle for one session, connect to the server over its channel,
heartbeat, answer the server's stop directive, close bounded (p4 parity).

Options:
  --session <id>        the session this worker serves (required; one worker per session)
  --data-dir <dir>      the server's data dir (its server.sock; required)
  --agent-dir <dir>     the agent dir (default: $PI_CODING_AGENT_DIR or ~/.pi/agent)
  --session-file <path> the session file (default: <agent-dir>/sessions/<session>.jsonl)
  --lock-wait <secs>    how long to wait for the session's process lock (default: 30)
  --help, -h            show this help

Timing knobs (env — the server reads the same env, one setting drives
both sides): PI_RUST_WORKER_HEARTBEAT_MS (5000), PI_RUST_WORKER_STALL_MS
(30000), PI_RUST_WORKER_IDLE_MS (300000), PI_RUST_WORKER_SERVER_SILENCE_MS
(300000). Exit codes: 0 clean · 1 boot/hello failure, a failed or slow
close, or a crash.";

/// The parsed `__worker` arguments.
#[derive(Debug)]
struct WorkerArgs {
    /// The session this worker serves (validated — a path-segment trust
    /// boundary: the lock file's name).
    session: String,
    /// The server's data dir (its `server.sock`).
    data_dir: PathBuf,
    /// The agent-dir flag (when absent: `$PI_CODING_AGENT_DIR` or
    /// `~/.pi/agent` — the same resolution as `serve`).
    agent_dir: Option<PathBuf>,
    /// The explicit session file (when absent: `<agent-dir>/sessions/<session>.jsonl`).
    session_file: Option<PathBuf>,
    /// How long to wait for the session's process lock (p4's start
    /// timeout shape — the failure names the lock).
    lock_wait: Duration,
}

/// `pi-rust __worker` — the worker entry (the hidden mode's dispatch
/// lives in `cli.rs`, next to `serve`/`status`). Boots the runtime,
/// lives the lifecycle, exits per the exit-code contract above.
pub async fn worker_main(args: &[String]) -> Result<i32> {
    let Some(parsed) = parse_worker_args(args)? else {
        println!("{WORKER_HELP}");
        return Ok(0);
    };
    // The crash hook FIRST (D34's fast path): a panic anywhere in the
    // worker reports itself over the channel, then exits 1 (the
    // unwinding drops the session's lock — the kernel releases it).
    install_crash_hook(&parsed);
    // The lifecycle loop is blocking channel I/O — it runs on a
    // blocking thread; the stop signal (SIGINT/SIGTERM/ctrl-c) is a
    // tokio task that flips the flag the loop checks every slice.
    let stop = Arc::new(AtomicBool::new(false));
    let loop_stop = Arc::clone(&stop);
    let task = tokio::task::spawn_blocking(move || run_worker(&parsed, &loop_stop));
    let signals = tokio::spawn(async move {
        wait_for_stop_signal(&stop).await;
    });
    let code = task
        .await
        .context("the worker task failed (a panic — the crash hook reported it)")?;
    signals.abort();
    Ok(code)
}

/// The stop-signal waiter: SIGINT/SIGTERM (POSIX — the supervisor's
/// group kill reaches the worker, which joined the serve process group,
/// the E7S3 shape) / the console ctrl-c event (Windows). A worker child
/// without a console is stopped by killing it — the kernel releases its
/// locks either way.
#[cfg(unix)]
async fn wait_for_stop_signal(stop: &AtomicBool) {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt()).expect("registering the SIGINT handler");
    let mut terminate = signal(SignalKind::terminate()).expect("registering the SIGTERM handler");
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    stop.store(true, Ordering::SeqCst);
}

#[cfg(windows)]
async fn wait_for_stop_signal(stop: &AtomicBool) {
    // Best effort (a console-less child never sees it — the kill path
    // is the Windows stop): the registration error must not read as a
    // signal, mirroring the E7S2 daemon's rule.
    if tokio::signal::ctrl_c().await.is_ok() {
        stop.store(true, Ordering::SeqCst);
    }
}

/// The lifecycle: boot → lock → connect/hello → heartbeat loop →
/// bounded close. Every failure path exits 1 (the exit-code contract);
/// the clean path (a stop directive, a signal, a gone server) exits per
/// [`bounded_close`]'s outcome (p4: 0 when the close settled).
fn run_worker(parsed: &WorkerArgs, stop: &AtomicBool) -> i32 {
    let knobs = WorkerKnobs::from_env();
    // 1. The process lock FIRST — p4's order ("a previous worker that
    //    still closes it finishes first"): the lock is taken BEFORE the
    //    store is opened, and the kernel holds it for the worker's
    //    whole life (released at any exit, even SIGKILL).
    let lock = match WorkerLock::acquire(&parsed.data_dir, &parsed.session, parsed.lock_wait) {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("pi-rust __worker: {e:#}");
            return 1;
        }
    };
    // 2. Boot the session runtime (the store handle — `session.rs`,
    //    D26b: create the v3 file or load it; the same store code the
    //    CLI runs on — not re-implemented).
    let session = match boot_session(parsed) {
        Ok(session) => session,
        Err(e) => {
            eprintln!("pi-rust __worker: {e:#}");
            return 1;
        }
    };
    let session_id = session.id();
    let session_path = session.path();
    corelog::line(&format!(
        "[core] worker {session_id}: session runtime booted ({} — pid {})",
        session_path.display(),
        std::process::id()
    ));
    // 3. Connect to the server's channel (D32 — the same `server.sock`;
    //    the server spawned this worker, so its channel is live — the
    //    retry covers a bind/accept race).
    let sock = socket_path(&parsed.data_dir);
    let mut client = match connect_retry(&sock, Duration::from_secs(3)) {
        Ok(client) => client,
        Err(e) => {
            eprintln!("pi-rust __worker: {e:#}");
            return 1;
        }
    };
    // 4. The hello (the registry's record must exist + the pid must
    //    match — a stale worker's hello is refused: the server
    //    restarted, this worker exits, p4's route-refusal shape).
    let pid = std::process::id();
    let hello = client.request(
        &Request::new(
            "worker.hello",
            json!({"session": parsed.session, "pid": pid}),
        ),
        Duration::from_secs(5),
    );
    let incarnation = match hello {
        Ok(response) if response.success => response
            .data
            .as_ref()
            .and_then(|d| d.get("incarnation"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        Ok(response) => {
            eprintln!(
                "pi-rust __worker: the server refused the hello: {}",
                response.error.unwrap_or_else(|| "(no message)".into())
            );
            return 1;
        }
        Err(e) => {
            eprintln!("pi-rust __worker: the hello failed: {e:#}");
            return 1;
        }
    };
    // The ready event (best effort — the lifecycle's first session
    // event; the server logs it and it resets the idle clock).
    let _ = client.request(
        &Request::new(
            "worker.event",
            json!({"session": parsed.session, "pid": pid, "event": "ready", "detail": {"incarnation": incarnation}}),
        ),
        Duration::from_secs(2),
    );
    // 5. The heartbeat loop (liveness + the server's directives).
    let outcome = heartbeat_loop(&mut client, parsed, &knobs, stop);
    // 6. The bounded close (p4's FORCED_EXIT parity). The stale-worker
    //    exit (a refused RE-hello — the server restarted and has no
    //    record of this worker) exits 1 REGARDLESS of the close outcome
    //    (the exit-code contract's refused-hello row); the close still
    //    runs — the lock releases, the store settles (p4's order).
    match outcome {
        HeartbeatOutcome::Close(reason) => bounded_close(client, session, lock, &reason),
        HeartbeatOutcome::Stale(reason) => {
            eprintln!("pi-rust __worker: {reason} — exiting 1 (the stale-worker route)");
            let _ = bounded_close(client, session, lock, &reason);
            1
        }
    }
}

/// The session file's path: the explicit flag, else
/// `<agent-dir>/sessions/<session>.jsonl` (the store's default root —
/// `serve`'s `store_roots[0]`, so the worker's sessions count in the
/// daemon's `status` payload on demand). Pure (the unit tests pin it).
fn session_file_path(agent_dir: &Path, session: &str, explicit: Option<&Path>) -> PathBuf {
    match explicit {
        Some(path) => path.to_path_buf(),
        None => agent_dir.join("sessions").join(format!("{session}.jsonl")),
    }
}

/// Boots the session runtime: resolves the agent dir (flag >
/// `$PI_CODING_AGENT_DIR` > `~/.pi/agent` — the `serve` resolution),
/// then CREATES the session file (v3 header, the session id from the
/// flag) or LOADS it (an existing file — the worker resumes the store).
fn boot_session(parsed: &WorkerArgs) -> Result<Session> {
    let agent_dir = match &parsed.agent_dir {
        Some(dir) => dir.clone(),
        None => crate::config::resolve_agent_dir(
            None,
            std::env::var("PI_CODING_AGENT_DIR").ok().as_deref(),
            &home_dir(),
        ),
    };
    let path = session_file_path(&agent_dir, &parsed.session, parsed.session_file.as_deref());
    if path.exists() {
        Session::load(&path).with_context(|| format!("loading the session file {}", path.display()))
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        // The display is read BEFORE the move into `create_id` (the
        // context closure borrows it).
        let display = path.display().to_string();
        Session::create_id(path, &cwd.to_string_lossy(), &parsed.session)
            .with_context(|| format!("creating the session file {display}"))
    }
}

/// This user's home dir (the `serve` twin — `$HOME`/`%USERPROFILE%`).
fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// Connects to the channel within `within` (100 ms retries — the
/// server's channel is live before it spawns workers; the retry covers
/// a bind/accept race and the Windows pipe's busy wait).
fn connect_retry(path: &Path, within: Duration) -> Result<ChannelClient> {
    let deadline = Instant::now() + within;
    loop {
        match ChannelClient::connect(path) {
            Ok(client) => return Ok(client),
            Err(e) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
                let _ = e;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("connecting to the server channel {}", path.display())
                })
            }
        }
    }
}

/// The heartbeat loop's outcome — the worker's exit route:
/// - [`HeartbeatOutcome::Close`]: a stop reason (the server's directive,
///   a signal, a gone server, the server-silence close): the worker runs
///   [`bounded_close`] and exits per its outcome (0 when the close
///   settled).
/// - [`HeartbeatOutcome::Stale`]: the designed stale-worker exit — the
///   re-hello after a reconnect was REFUSED (the server has no record of
///   this worker: it restarted). The close still runs (the lock
///   releases, the store settles), but the exit code is 1 regardless of
///   the close outcome (the exit-code contract's refused-hello row).
enum HeartbeatOutcome {
    Close(String),
    Stale(String),
}

/// What a [`resync`] gave (fix-round-1 #1/#2 — the reconnect after a
/// connection-level heartbeat failure).
enum Resync {
    /// The fresh channel carries a successful re-`worker.hello` — the
    /// loop continues on it.
    Resynced,
    /// The re-hello was REFUSED (the server has no record of this
    /// worker — e.g. it restarted): the stale-worker exit.
    Stale(String),
    /// The reconnect itself failed (the server went away between the
    /// gone-probe and the connect): a failure sample — the loop retries
    /// (its probe catches a truly gone server at once).
    Failed(String),
}

/// The resync (fix-round-1 #1/#2 — the one fix that closes both): the
/// suspect `client` is dropped and rebuilt. A fresh [`ChannelClient`]
/// has an EMPTY read buffer — the stale answer that desynchronized the
/// old one (a timed-out answer landing after the deadline, consumed by
/// the next request and failing the id check — the channel then runs one
/// answer behind forever) dies with the connection — and the fresh
/// connection rides whichever server holds the path NOW (a restart's new
/// process included; p4's link-identity semantics: the heartbeat and the
/// liveness ride the same link). The re-`worker.hello` is the fork:
/// answered ok → [`Resync::Resynced`]; refused (no record — the server
/// restarted) → [`Resync::Stale`]; the reconnect failing →
/// [`Resync::Failed`].
fn resync(client: &mut ChannelClient, parsed: &WorkerArgs) -> Resync {
    let sock = socket_path(&parsed.data_dir);
    // The connect retry covers a restarted server's bind/accept race —
    // but shorter than the initial connect's (the gone-probe above
    // already said the server is reachable, and the loop retries anyway).
    let mut fresh = match connect_retry(&sock, Duration::from_secs(2)) {
        Ok(client) => client,
        Err(e) => return Resync::Failed(format!("the reconnect failed: {e:#}")),
    };
    let hello = fresh.request(
        &Request::new(
            "worker.hello",
            json!({"session": parsed.session, "pid": std::process::id()}),
        ),
        Duration::from_secs(2),
    );
    match hello {
        Ok(response) if response.success => {
            // The old client drops HERE — its dead connection and its
            // stale buffer go with it (the desync dies with it).
            *client = fresh;
            Resync::Resynced
        }
        Ok(response) => Resync::Stale(format!(
            "the server refused the re-hello: {}",
            response.error.unwrap_or_else(|| "(no message)".into())
        )),
        Err(e) => Resync::Failed(format!("the re-hello failed: {e:#}")),
    }
}

/// The heartbeat loop: one `worker.heartbeat` per interval; the answer
/// carries the server's directive (`{stop, reason}` — the lean
/// server→worker channel, D32's documented deviation). Failure sampling
/// (p4 parity, lean):
///
/// - a connection-level failure (the server GONE — EOF/reset): probed
///   once with a `ping` exchange — `NobodyHeld` confirms it (p4: "a
///   server that is gone is seen at once"); the worker stops now.
/// - an answer that never comes (the server ALIVE but stalled): a
///   silence sample; past [`WorkerKnobs::server_silence`] (p4's
///   `SERVER_SILENCE_MS` — 5 min) the worker closes its link and exits
///   (p4: the close "only fires on a server that lives but stalls").
/// - an ERROR answer (no record / pid mismatch — the server lost this
///   worker): a protocol-level stop, not a retry (the worker exits 1).
/// - ANY other connection-level `request` error (a timeout, EOF/EPIPE,
///   an id mismatch — the stale answer's tell): the client is
///   UNTRUSTWORTHY — a timed-out answer can still land in its persistent
///   read buffer (the next request consumes it and fails the id check:
///   the channel then runs one answer behind FOREVER — the stop
///   directive included), and a dead connection after a server restart
///   keeps failing while the gone-probe rides a FRESH one. The worker
///   RESYNCS (fix-round-1 #1/#2 — [`resync`]): drop the client,
///   reconnect, re-`worker.hello` — answered ok → the loop carries on
///   (a fresh buffer, no desync); REFUSED (no record — the server
///   restarted) → [`HeartbeatOutcome::Stale`], the designed stale-worker
///   exit (non-zero); the reconnect itself failing → a silence sample
///   (the loop retries; its probe catches a truly gone server at once).
fn heartbeat_loop(
    client: &mut ChannelClient,
    parsed: &WorkerArgs,
    knobs: &WorkerKnobs,
    stop: &AtomicBool,
) -> HeartbeatOutcome {
    let interval = knobs.heartbeat.max(Duration::from_millis(50));
    let mut first_failure: Option<Instant> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            return HeartbeatOutcome::Close("the stop signal (SIGINT/SIGTERM)".to_string());
        }
        let request = Request::new(
            "worker.heartbeat",
            json!({"session": parsed.session, "pid": std::process::id()}),
        );
        // The read deadline is one interval: the server answers a
        // heartbeat immediately; silence past an interval is a failure
        // sample, never a hang.
        match client.request(&request, interval) {
            Ok(response) if response.success => {
                first_failure = None;
                let data = response.data.unwrap_or(Value::Null);
                if data.get("stop").and_then(Value::as_bool).unwrap_or(false) {
                    let reason = data
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("the server asked this worker to stop")
                        .to_string();
                    return HeartbeatOutcome::Close(reason);
                }
            }
            Ok(response) => {
                // An error answer: the server does not know this worker
                // (a restart took its record) — protocol-level stop.
                return HeartbeatOutcome::Close(format!(
                    "the server refused the worker: {}",
                    response.error.unwrap_or_else(|| "(no message)".into())
                ));
            }
            Err(e) => {
                let now = Instant::now();
                // The silence clock starts at the FIRST failure of a run
                // (fix-round-1 #3 — `*first_failure.get_or_insert(now) =
                // now` reset it on EVERY failure, so `silent` was always
                // 0 and the server-silence close below was dead code).
                // The reset-on-success stays in the Ok arm.
                if first_failure.is_none() {
                    first_failure = Some(now);
                }
                // The server-gone probe (p4 parity — "seen at once"):
                // a fresh `ping` exchange against the channel. NobodyHeld
                // = the server is gone → stop now (the close still runs:
                // the worker.stop is best-effort, the sweeper is the
                // backstop). Alive-but-silent = a sample of the 5-minute
                // server-silence close.
                let probed = matches!(
                    crate::server::exchange(
                        &socket_path(&parsed.data_dir),
                        &Request::new("ping", json!({})),
                        Duration::from_secs(1)
                    ),
                    Ok(crate::server::Exchange::Answered(_))
                        | Ok(crate::server::Exchange::TimedOut)
                );
                if !probed {
                    return HeartbeatOutcome::Close(format!("the server went away ({e:#})"));
                }
                let silent = now.saturating_duration_since(first_failure.unwrap_or(now));
                if silent > knobs.server_silence {
                    return HeartbeatOutcome::Close(format!(
                        "the server stayed silent for more than {:?} ({e:#})",
                        knobs.server_silence
                    ));
                }
                // The resync (fix-round-1 #1/#2): every error above makes
                // this client UNTRUSTWORTHY — a timed-out answer can land
                // in its persistent read buffer a moment later (the next
                // request consumes it and fails the id check: the channel
                // then runs one answer behind FOREVER — the stop directive
                // included), and EOF/EPIPE after a server restart means the
                // connection is dead while the probe above rides a FRESH
                // one. Drop it, reconnect, re-`worker.hello`: a fresh
                // buffer kills the desync; a refused re-hello (no record —
                // the server restarted) is the stale-worker exit.
                match resync(client, parsed) {
                    Resync::Resynced => {
                        // The fresh channel answered hello — the server is
                        // reachable again; the silence clock restarts from
                        // this contact.
                        first_failure = None;
                        corelog::line(&format!(
                            "[core] worker {}: heartbeat failure ({e:#}) — resynced (reconnect + re-hello answered); the server-silence close fires past {:?}",
                            parsed.session, knobs.server_silence
                        ));
                    }
                    Resync::Stale(message) => return HeartbeatOutcome::Stale(message),
                    Resync::Failed(message) => {
                        corelog::line(&format!(
                            "[core] worker {}: heartbeat failure ({e:#}); the resync failed ({message}) — sampling the server-silence close (fires past {:?})",
                            parsed.session, knobs.server_silence
                        ));
                    }
                }
            }
        }
        // Sleep the interval in small slices — the stop signal lands
        // within one slice, not one interval.
        let deadline = Instant::now() + interval;
        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return HeartbeatOutcome::Close("the stop signal (SIGINT/SIGTERM)".to_string());
            }
            let rest = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(rest.min(Duration::from_millis(50)));
        }
    }
}

/// The bounded close (p4's `FORCED_EXIT_MS = 3000` + exit-code parity):
/// tell the server (`worker.stop` — best effort; the sweeper's
/// exit/stall detection is the backstop when the server is gone), then
/// close the runtime on its own thread — the session (the store settles;
/// JSONL v3's writes were synchronous, the drop closes the file), then
/// the process lock (the kernel releases it) — p4's order. The main
/// thread waits [`FORCED_EXIT`]: a close that fails or outlasts it exits
/// NON-ZERO (p4: "exits non-zero when a close failed or took over 3 s").
fn bounded_close(
    mut client: ChannelClient,
    session: Session,
    lock: WorkerLock,
    reason: &str,
) -> i32 {
    let pid = std::process::id();
    // The session id is read BEFORE the session moves into the close
    // thread (the log lines below name it).
    let session_id = session.id();
    let _ = client.request(
        &Request::new(
            "worker.stop",
            json!({"session": session_id, "pid": pid, "reason": reason}),
        ),
        Duration::from_secs(1),
    );
    client.disconnect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // A panicking close is a failed close (the crash hook reports
        // it; the exit code below is the contract's).
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(session); // the store closes first (p4: host, then store)
            drop(lock); // then the process lock releases (kernel)
        }));
        let _ = tx.send(result.is_ok());
    });
    match rx.recv_timeout(FORCED_EXIT) {
        Ok(true) => {
            // The exit-code claim is NOT in the line: the stale-worker
            // route (fix-round-1 #2) runs this close and then exits 1
            // regardless — the line is the worker's, the code is the
            // caller's.
            corelog::line(&format!("[core] worker {session_id}: closed ({reason})"));
            0
        }
        Ok(false) => {
            eprintln!("pi-rust __worker: its close failed — exiting 1");
            1
        }
        Err(_) => {
            // p4's line, verbatim shape: the close thread is detached —
            // the process exits regardless (its remaining work dies
            // with it; the server's sweeper reaps the exit).
            eprintln!(
                "pi-rust __worker: its close did not finish within {} s — exiting 1",
                FORCED_EXIT.as_secs()
            );
            1
        }
    }
}

/// The crash hook (D34's fast path + p4's `fatal`): a panic anywhere in
/// the worker prints its message, reports it over the channel
/// (`worker.crash` — best effort; the server's sweeper is the backstop
/// when the channel is gone), and the unwinding exits 1.
fn install_crash_hook(parsed: &WorkerArgs) {
    let session = parsed.session.clone();
    let sock = socket_path(&parsed.data_dir);
    std::panic::set_hook(Box::new(move |info| {
        let message = match info.payload().downcast_ref::<&str>() {
            Some(s) => (*s).to_string(),
            None => match info.payload().downcast_ref::<String>() {
                Some(s) => s.clone(),
                None => "unknown panic payload".to_string(),
            },
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        eprintln!("pi-rust __worker {session}: fatal: {message} ({location})");
        if let Ok(mut client) = ChannelClient::connect(&sock) {
            let _ = client.request(
                &Request::new(
                    "worker.crash",
                    json!({"session": session, "pid": std::process::id(), "error": format!("{message} ({location})")}),
                ),
                Duration::from_secs(2),
            );
        }
    }));
}

/// Parses the `__worker` arguments: `--help`/`-h` → `None` (the help
/// print); the required `--session`/`--data-dir`; the optional
/// `--agent-dir`/`--session-file`/`--lock-wait`; the typed rejection of
/// anything else. The session id is validated HERE (the trust boundary
/// — before any path use, both here and at `worker.spawn`).
fn parse_worker_args(args: &[String]) -> Result<Option<WorkerArgs>> {
    let mut session: Option<String> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut agent_dir: Option<PathBuf> = None;
    let mut session_file: Option<PathBuf> = None;
    let mut lock_wait: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--session" => session = Some(val(args, &mut i, "--session")?),
            "--data-dir" => data_dir = Some(PathBuf::from(val(args, &mut i, "--data-dir")?)),
            "--agent-dir" => agent_dir = Some(PathBuf::from(val(args, &mut i, "--agent-dir")?)),
            "--session-file" => {
                session_file = Some(PathBuf::from(val(args, &mut i, "--session-file")?))
            }
            "--lock-wait" => lock_wait = Some(val(args, &mut i, "--lock-wait")?),
            other => bail!("__worker: unknown argument {other} (see pi-rust __worker --help)"),
        }
        i += 1;
    }
    let session = session.context("__worker: --session <id> is required")?;
    let data_dir = data_dir.context("__worker: --data-dir <dir> is required")?;
    if !valid_session_id(&session) {
        bail!("__worker: {session:?} is no valid session id (one path segment, never `.`/`..`)");
    }
    let lock_wait = match lock_wait {
        None => Duration::from_secs(30),
        Some(v) => Duration::from_secs_f64(
            v.parse::<f64>()
                .with_context(|| format!("__worker: --lock-wait {v:?} is no number of seconds"))?,
        ),
    };
    Ok(Some(WorkerArgs {
        session,
        data_dir,
        agent_dir,
        session_file,
        lock_wait,
    }))
}

/// The value of a `--flag <value>` argument (the next one — the
/// `serve`/`status` twin).
fn val(args: &[String], i: &mut usize, flag: &str) -> Result<String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .with_context(|| format!("missing value for {flag}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[&str]) -> Vec<String> {
        pairs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_argument_parsing_covers_the_surface() {
        // --help: the help print (None).
        assert!(parse_worker_args(&args(&["--help"])).unwrap().is_none());
        assert!(parse_worker_args(&args(&["-h"])).unwrap().is_none());
        // The required pair + the optional ones.
        let parsed = parse_worker_args(&args(&[
            "--session",
            "s1",
            "--data-dir",
            "/d",
            "--agent-dir",
            "/a",
            "--session-file",
            "/f.jsonl",
            "--lock-wait",
            "2.5",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(parsed.session, "s1");
        assert_eq!(parsed.data_dir, PathBuf::from("/d"));
        assert_eq!(parsed.agent_dir, Some(PathBuf::from("/a")));
        assert_eq!(parsed.session_file, Some(PathBuf::from("/f.jsonl")));
        assert_eq!(parsed.lock_wait, Duration::from_secs_f64(2.5));
        // The defaults: the 30 s lock wait, no agent/session overrides.
        let plain = parse_worker_args(&args(&["--session", "s1", "--data-dir", "/d"]))
            .unwrap()
            .unwrap();
        assert_eq!(plain.lock_wait, Duration::from_secs(30));
        assert!(plain.agent_dir.is_none());
        assert!(plain.session_file.is_none());
    }

    #[test]
    fn the_argument_parsing_rejects_bad_shapes() {
        // Missing required flags.
        assert!(parse_worker_args(&args(&[])).is_err());
        assert!(parse_worker_args(&args(&["--session", "s1"])).is_err());
        assert!(parse_worker_args(&args(&["--data-dir", "/d"])).is_err());
        // A missing flag value; an unknown argument.
        assert!(parse_worker_args(&args(&["--session"])).is_err());
        assert!(parse_worker_args(&args(&["--nope"])).is_err());
        // The trust boundary: a session id that is no path segment.
        for bad in ["..", "a/b", "a b", "", "-x", &"x".repeat(129)] {
            let err =
                parse_worker_args(&args(&["--session", bad, "--data-dir", "/d"])).unwrap_err();
            assert!(
                format!("{err:#}").contains("no valid session id"),
                "{bad:?} is refused: {err:#}"
            );
        }
        // A non-numeric lock wait.
        assert!(parse_worker_args(&args(&[
            "--session",
            "s1",
            "--data-dir",
            "/d",
            "--lock-wait",
            "soon"
        ]))
        .is_err());
    }

    #[test]
    fn the_session_file_defaults_to_the_store_root() {
        let agent = Path::new("/agent");
        // The default: <agent-dir>/sessions/<session>.jsonl (the store's
        // default root — the worker's sessions count in `status`).
        assert_eq!(
            session_file_path(agent, "s1", None),
            Path::new("/agent/sessions/s1.jsonl")
        );
        // The explicit file wins.
        assert_eq!(
            session_file_path(agent, "s1", Some(Path::new("/f.jsonl"))),
            Path::new("/f.jsonl")
        );
    }

    #[test]
    fn the_help_names_the_mode_and_the_knobs() {
        // Internal mode: the help says so (and the main --help never
        // names it — the e2e asserts that side).
        assert!(WORKER_HELP.contains("__worker"));
        assert!(WORKER_HELP.contains("not user-facing"));
        assert!(WORKER_HELP.contains("PI_RUST_WORKER_HEARTBEAT_MS"));
        assert!(WORKER_HELP.contains("Exit codes"));
    }
}
