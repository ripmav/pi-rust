//! E7S2 — `pi-rust serve` / `pi-rust status`: the server daemon (D25) on
//! the lean rust-native equivalent (D24), riding the E7S1 channel
//! ([`crate::server`], ADR 0008, Epic E7 in `docs/epics.md`).
//!
//! **What it is:** the first slice of the p4 server architecture that
//! runs as a process. `serve` takes the `server.sock` lock via the E7S1
//! channel (single instance — a second `serve` sees [`Take::Held`] and
//! refuses), holds the managed objects (D28: the agent-dir via the
//! existing config resolution + the JSONL v3 session store, D26b — the
//! store's roots, counted on demand through the existing
//! [`crate::session::list_roots`], no new store format), and serves the
//! channel with a handler answering `ping` + `status` (D27).
//! `pi-rust status` is the client: it asks the running server and prints
//! the answer (human-readable, or `--json` passthrough).
//!
//! **Lifecycle (D29):** `serve` runs FOREGROUND — no daemonizing, no
//! detach, no supervisor (that is E7S3); worker/session spawning stays
//! E7S4 (D26a), the control CLI (`start/stop/restart/list/paths`) stays
//! E7S5, the file-layout rework stays E7S6 (the provisional data-dir
//! from E7S1 stays, see below). Graceful shutdown on SIGINT/SIGTERM
//! (Windows: the console ctrl-c event) stops the serve loop and releases
//! the lock ([`ServerChannel::release`](crate::server::ServerChannel::release)
//! — idempotent; the drop repeats it). A killed server's socket file is
//! stale and the next take cleans it up (the E7S1 path).
//!
//! **Command set (D27 — open, assumed until decided):** `ping` (liveness
//! echo) + `status` only; the full control surface stays E7S5.
//!
//! **Status payload field set** (the `status` answer's `data`; open per
//! D27, documented here as the contract):
//!
//! | field           | type       | meaning                                            |
//! |-----------------|------------|----------------------------------------------------|
//! | `version`       | string     | the pi-rust version serving (`CARGO_PKG_VERSION`) |
//! | `pid`           | number     | the server process's pid                          |
//! | `uptime_s`      | number     | seconds since the server started (ms precision)   |
//! | `data_dir`      | string     | the private data dir holding `server.sock`        |
//! | `agent_dir`     | string     | the managed agent dir                             |
//! | `store_path`    | string     | the primary session-store root (`store_roots[0]`, the default `<agent_dir>/sessions`) |
//! | `store_roots`   | string[]   | every session-store root scanned (default + a settings/flag `sessionDir`; overlapping roots deduped — see `dedup_store_roots`) |
//! | `session_count` | number     | session files under the roots (JSONL v3, D26b)    |
//!
//! **Data dir (PROVISIONAL until E7S6):** without `--data-dir`, the
//! channel's provisional platform dir (`<platform config>/pi-rust`,
//! [`provisional_data_dir`](crate::server::provisional_data_dir)) — the
//! E7S1 caveat carries over verbatim (the short-path limit, the symlink
//! short path: E7S6's, not this story's). `--data-dir` exists on both
//! subcommands so a test/development run never touches the real home
//! dir (the e2e drives it).
//!
//! **Out of this story (per the epic):** supervisor/detach/backoff
//! (E7S3), session/worker spawning + IPC (E7S4), the control CLI
//! (E7S5), file-layout rework (E7S6), the session-store bridge (E7S7).
//! No session/worker spawning happens here — the daemon's hold is lean
//! (D28); the pi-rust core becomes the managed work object in E7S4.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::server::framing::{Request, Response};
use crate::server::{exchange, provisional_data_dir, socket_path, Exchange, ServerChannel, Take};

/// How long the `status` client waits for the server's answer (one
/// deadline for write + answer — the E7S1 `exchange` rule; p4's one
/// `ASK_MS` shape).
const STATUS_ASK_TIMEOUT: Duration = Duration::from_secs(5);

const SERVE_HELP: &str = "\
Usage: pi-rust serve [options]

Run the pi-rust server daemon in the foreground (E7S2, D29): it takes the
server socket lock (single instance), holds the session store + agent dir
(D28) and answers `ping`/`status` over the channel (D27). Stop it with
SIGINT/SIGTERM (Windows: ctrl-c) — the graceful shutdown releases the
lock. The control CLI (start/stop/restart/list/paths) lands with E7S5.

Options:
  --data-dir <dir>     the private data dir holding server.sock (default: the
                       provisional platform dir — <platform config>/pi-rust)
  --agent-dir <dir>    the agent dir (default: $PI_CODING_AGENT_DIR or ~/.pi/agent)
  --session-dir <dir>  session-store override (precedence: flag > env > settings)
  --help, -h           show this help";

const STATUS_HELP: &str = "\
Usage: pi-rust status [options]

Ask the running pi-rust server for its status (E7S2): connects to the
data dir's server.sock and prints the server's status answer (human-
readable, or --json passthrough). Exit 1 when no server runs.

Options:
  --data-dir <dir>  the data dir whose server.sock answers (default: the
                    provisional platform dir)
  --json            print the status payload as JSON
  --help, -h        show this help";

// ── the managed-object hold (D28) ───────────────────────────────────────

/// The daemon's managed objects (D28 — lean hold): the agent dir and
/// the session store's roots, plus the daemon's identity (pid, start
/// instant) for `status`. No session/worker lifecycle lives here (E7S4);
/// the store is the on-disk JSONL v3 files (D26b) — the "handle" is the
/// roots, counted on demand through the existing session listing (no new
/// store format, no rewriting the store).
#[derive(Debug)]
pub struct DaemonHold {
    /// When the server started (the uptime origin).
    started: Instant,
    /// The server process's pid.
    pid: u32,
    /// The private data dir holding `server.sock`.
    data_dir: PathBuf,
    /// The managed agent dir.
    agent_dir: PathBuf,
    /// The session-store roots scanned for `session_count` (the default
    /// `<agent_dir>/sessions` first, then a settings/flag `sessionDir`).
    store_roots: Vec<PathBuf>,
}

impl DaemonHold {
    /// A hold over the given dirs/roots, started now.
    pub fn new(data_dir: PathBuf, agent_dir: PathBuf, store_roots: Vec<PathBuf>) -> Self {
        DaemonHold {
            started: Instant::now(),
            pid: std::process::id(),
            data_dir,
            agent_dir,
            store_roots,
        }
    }

    /// The `status` payload (the field set the module docs document).
    /// `session_count` reads the store through the existing listing
    /// (WP-609's `list_roots` — unreadable/unparseable files are skipped
    /// there, the same rule as `--list-sessions`).
    pub fn status_payload(&self) -> Value {
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "pid": self.pid,
            "uptime_s": round_ms(self.started.elapsed().as_secs_f64()),
            "data_dir": self.data_dir.display().to_string(),
            "agent_dir": self.agent_dir.display().to_string(),
            "store_path": self.store_roots.first().map(|p| p.display().to_string()),
            "store_roots": self.store_roots.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "session_count": crate::session::list_roots(&self.store_roots).len(),
        })
    }
}

/// Milliseconds of precision for the uptime seconds (the payload stays
/// stable-looking; sub-ms floats would churn every answer).
fn round_ms(secs: f64) -> f64 {
    (secs * 1000.0).round() / 1000.0
}

/// The channel handler (D27: `ping` + `status`; anything else is a typed
/// unknown-command error — the control surface stays E7S5).
fn handle(daemon: &DaemonHold, req: Request) -> Response {
    match req.command.as_str() {
        "ping" => Response::ok(req.id, "ping", Some(json!({"pong": true, "pid": daemon.pid}))),
        "status" => Response::ok(req.id, "status", Some(daemon.status_payload())),
        other => Response::err(
            req.id,
            other,
            format!("unknown command {other} — the server answers ping and status (the control surface lands with E7S5)"),
        ),
    }
}

// ── serve ────────────────────────────────────────────────────────────────

/// The parsed `serve` arguments.
#[derive(Debug, Default)]
struct ServeArgs {
    data_dir: Option<PathBuf>,
    agent_dir: Option<PathBuf>,
    session_dir: Option<String>,
}

/// `pi-rust serve` — the daemon (foreground per D29). Takes the lock,
/// holds the managed objects, serves `ping`/`status`, releases the lock
/// on graceful shutdown. Exit codes per the repo convention: 0 clean,
/// 1 fatal (a held channel — "already running" — is a startup refusal).
pub async fn serve(args: &[String]) -> Result<i32> {
    let Some(parsed) = parse_serve_args(args)? else {
        println!("{SERVE_HELP}");
        return Ok(0);
    };
    // The managed agent dir (D28): the existing config resolution
    // (flag > $PI_CODING_AGENT_DIR > ~/.pi/agent — `resolve_agent_dir`),
    // created privately like every other run (cli.rs's rule).
    let agent_dir = crate::config::resolve_agent_dir(
        parsed.agent_dir.as_deref(),
        std::env::var("PI_CODING_AGENT_DIR").ok().as_deref(),
        &home_dir(),
    );
    crate::config::ensure_agent_dir(&agent_dir).context("ensuring the agent dir")?;
    // The session-store roots (D26b — JSONL v3 on disk): the flag > env >
    // settings precedence (cli.rs's rule, E5S21), then the shared listing
    // roots (the default `<agent_dir>/sessions` + the custom dir).
    let agent_config = crate::config::load(&agent_dir).with_context(|| "loading agent config")?;
    let session_dir = parsed
        .session_dir
        .or_else(|| {
            std::env::var("PI_CODING_AGENT_SESSION_DIR")
                .ok()
                .filter(|v| !v.is_empty())
        })
        .or_else(|| agent_config.session_dir.clone());
    // The daemon's own dedup: overlapping roots (a custom `sessionDir`
    // pointing at the default `<agent_dir>/sessions` — the same path, a
    // trailing-slash variant, or a symlink to it) would collect the same
    // session files twice and `session_count` would report 2× the real
    // number (see `dedup_store_roots`).
    let store_roots = dedup_store_roots(crate::cli::listing_roots(
        &agent_dir,
        session_dir.as_deref(),
    ));
    // The data dir: --data-dir or the provisional platform dir (E7S1 —
    // provisional until E7S6; the take creates it privately, 0700).
    let data_dir = match parsed.data_dir {
        Some(d) => d,
        None => provisional_data_dir()?,
    };
    // The lock (the p4 bootstrap order: `server.sock` is taken FIRST —
    // it is the server's lock). A live holder → the refusal (exit 1).
    let channel = match ServerChannel::take(&data_dir) {
        Ok(Take::Taken(channel)) => channel,
        Ok(Take::Held) => {
            eprintln!("{}", already_running_message(&data_dir));
            return Ok(1);
        }
        Err(e) => return Err(e).context("taking the server channel"),
    };
    let channel = Arc::new(channel);
    let daemon = Arc::new(DaemonHold::new(
        data_dir.clone(),
        agent_dir.clone(),
        store_roots,
    ));
    crate::corelog::line(&format!(
        "[core] server: serving on {} (pid {}, agent dir {}, {} session-store root(s))",
        channel.path().display(),
        daemon.pid,
        agent_dir.display(),
        daemon.status_store_root_count()
    ));
    // Graceful shutdown (D29 foreground): SIGINT/SIGTERM (Windows:
    // ctrl-c) stops the serve loop; the shutdown releases the lock after
    // the loop ends (the p4 order — the socket closes last).
    let stopper_channel = Arc::clone(&channel);
    let stopper = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        stopper_channel.stop();
    });
    let serve_channel = Arc::clone(&channel);
    let serve_daemon = Arc::clone(&daemon);
    let served = tokio::task::spawn_blocking(move || {
        serve_channel.serve(move |req| handle(&serve_daemon, req))
    })
    .await;
    // The loop ended without a signal (an error, a join failure): cancel
    // the waiter (a signal afterwards must not touch a stopped channel).
    stopper.abort();
    match served {
        Ok(Ok(())) => {}
        Ok(Err(e)) => bail!("the server channel ended with an error: {e}"),
        Err(e) => bail!("the server task failed: {e}"),
    }
    // The graceful shutdown releases the lock (idempotent; the channel's
    // drop repeats it). The store needs no close: JSONL v3 lives on disk,
    // read on demand (D26b — no store handle to flush).
    channel.release();
    crate::corelog::line(&format!("[core] server: shut down (pid {})", daemon.pid));
    Ok(0)
}

/// The daemon's store roots with the overlaps removed: a custom
/// `sessionDir` pointing at the default `<agent_dir>/sessions` (the same
/// path, a trailing-slash variant, or a symlink to it) would otherwise be
/// listed twice — the same session files counted under both roots and
/// `session_count` reporting 2× the real number (the shared
/// `listing_roots`/`list_roots` accessors do no per-root dedup; the
/// accessor-level fix is a documented follow-up, not a silent E7S2 edit —
/// it would also change `--list-sessions`/the TUI picker).
///
/// The dedup key is the canonicalized root when it resolves; when
/// canonicalization fails (the common case: the root does not exist) the
/// original path is the key — a root that does not exist contributes no
/// session files anyway (`list_roots` skips absent roots), so the
/// fallback can never double-count, and keeping the original spelling
/// preserves the payload's honesty (the roots are the configured ones).
/// The first root wins, so the primary `store_path` stays the default
/// (`listing_roots` always pushes it first).
fn dedup_store_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut keys: Vec<PathBuf> = Vec::with_capacity(roots.len());
    let mut out: Vec<PathBuf> = Vec::with_capacity(roots.len());
    for root in roots {
        let key = root.canonicalize().unwrap_or_else(|_| root.clone());
        if !keys.contains(&key) {
            keys.push(key);
            out.push(root);
        }
    }
    out
}

impl DaemonHold {
    /// The store-root count (the startup log line's tail).
    fn status_store_root_count(&self) -> usize {
        self.store_roots.len()
    }
}

/// The refusal a second `serve` prints when a live server holds the
/// channel (the p4 message shape: "another server runs on <data dir>").
fn already_running_message(data_dir: &Path) -> String {
    format!(
        "pi-rust: another pi-rust server already runs on {} — refusing to start a second one",
        data_dir.display()
    )
}

/// Waits for the graceful-shutdown signal: SIGINT/SIGTERM on POSIX, the
/// console ctrl-c event on Windows (Windows has no SIGTERM; a
/// test-managed child without a console is stopped by killing it — the
/// kernel frees the pipe's name at process exit, the E7S1 Windows path).
#[cfg(unix)]
async fn wait_for_shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt()).expect("registering the SIGINT handler");
    let mut terminate = signal(SignalKind::terminate()).expect("registering the SIGTERM handler");
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
}

#[cfg(windows)]
async fn wait_for_shutdown_signal() {
    // The registration ERROR must not read as the signal (a swallowed
    // `Err` would shut the daemon down right after startup, exit 0
    // "clean", having served nothing) — `.expect` mirrors the POSIX
    // lines: a contained stopper-task panic; a killed child still
    // releases via the kernel.
    tokio::signal::ctrl_c()
        .await
        .expect("registering the ctrl-c handler");
}

fn parse_serve_args(args: &[String]) -> Result<Option<ServeArgs>> {
    let mut out = ServeArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--data-dir" => out.data_dir = Some(PathBuf::from(val(args, &mut i, "--data-dir")?)),
            "--agent-dir" => out.agent_dir = Some(PathBuf::from(val(args, &mut i, "--agent-dir")?)),
            "--session-dir" => out.session_dir = Some(val(args, &mut i, "--session-dir")?),
            other => bail!("serve: unknown argument {other} (see pi-rust --help)"),
        }
        i += 1;
    }
    Ok(Some(out))
}

// ── status (the client) ──────────────────────────────────────────────────

/// The parsed `status` arguments.
#[derive(Debug, Default)]
struct StatusArgs {
    data_dir: Option<PathBuf>,
    json: bool,
}

/// `pi-rust status` — the server's client: ask `status` over the channel,
/// print the answer. Exit codes per the repo convention: 0 clean, 1 when
/// no server runs (`NobodyHeld` → the clear "not running" error) or the
/// answer failed.
pub fn status(args: &[String]) -> Result<i32> {
    let Some(parsed) = parse_status_args(args)? else {
        println!("{STATUS_HELP}");
        return Ok(0);
    };
    let data_dir = match parsed.data_dir {
        Some(d) => d,
        None => provisional_data_dir()?,
    };
    let path = socket_path(&data_dir);
    match exchange(
        &path,
        &Request::new("status", json!({})),
        STATUS_ASK_TIMEOUT,
    )? {
        Exchange::NobodyHeld => {
            eprintln!(
                "pi-rust: server not running — no server answers on {}",
                path.display()
            );
            Ok(1)
        }
        Exchange::TimedOut => {
            eprintln!(
                "pi-rust: the server on {} did not answer within the deadline",
                path.display()
            );
            Ok(1)
        }
        Exchange::Answered(response) => {
            if !response.success {
                eprintln!(
                    "pi-rust: the server answered its status with an error: {}",
                    response.error.as_deref().unwrap_or("(no message)")
                );
                return Ok(1);
            }
            let payload = response.data.unwrap_or(Value::Null);
            if parsed.json {
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                print!("{}", format_status_human(&payload));
            }
            Ok(0)
        }
    }
}

/// The human-readable status print (the p4 `status` shape: `running` +
/// aligned rows). A payload field that is missing/unreadable renders as
/// `-` (the payload is this server's own contract — a mismatch is
/// visible, not hidden).
fn format_status_human(payload: &Value) -> String {
    let text = |key: &str| match payload.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(v @ (Value::Number(_) | Value::Bool(_))) => v.to_string(),
        _ => "-".to_string(),
    };
    let row = |name: &str, value: String| format!("  {name:<14}{value}\n");
    let uptime = payload
        .get("uptime_s")
        .and_then(Value::as_f64)
        .map(|s| format!("{s:.1} s"))
        .unwrap_or_else(|| "-".to_string());
    let sessions = payload
        .get("session_count")
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "-".to_string());
    let mut out = String::from("running\n");
    out.push_str(&row("version", text("version")));
    out.push_str(&row("pid", text("pid")));
    out.push_str(&row("uptime", uptime));
    out.push_str(&row("data dir", text("data_dir")));
    out.push_str(&row("agent dir", text("agent_dir")));
    out.push_str(&row("store", text("store_path")));
    // The extra roots only when a custom session dir extends the store
    // (the default single-root store reads as `store` alone).
    if let Some(roots) = payload.get("store_roots").and_then(Value::as_array) {
        if roots.len() > 1 {
            let joined = roots
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&row("store roots", joined));
        }
    }
    out.push_str(&row("sessions", sessions));
    out
}

fn parse_status_args(args: &[String]) -> Result<Option<StatusArgs>> {
    let mut out = StatusArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--data-dir" => out.data_dir = Some(PathBuf::from(val(args, &mut i, "--data-dir")?)),
            "--json" => out.json = true,
            other => bail!("status: unknown argument {other} (see pi-rust --help)"),
        }
        i += 1;
    }
    Ok(Some(out))
}

/// The value of a `--flag <value>` argument (the next one).
fn val(args: &[String], i: &mut usize, flag: &str) -> Result<String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .with_context(|| format!("missing value for {flag}"))
}

/// This user's home dir (`$HOME` / `%USERPROFILE%` — the env the
/// agent-dir resolution reads; `src/server/mod.rs`'s `home_dir` is the
/// channel-internal twin, crate-private).
fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;

    /// A SHORT temp dir on purpose (the E7S1 rule — the data dir +
    /// `/server.sock` + the take's temporary name must fit the
    /// socket-path limit; the symlink fix is E7S6's).
    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-e7s2-{}-{}",
            tag,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A daemon hold over fresh dirs with `n` real session files (the
    /// store written through the real v3 writer — D26b).
    fn hold_with_sessions(tag: &str, n: usize) -> (PathBuf, PathBuf, DaemonHold) {
        let dir = temp_dir(tag);
        let agent = dir.join("agent");
        let sessions = agent.join("sessions");
        for i in 0..n {
            Session::create(
                sessions.join(format!("s{i}.jsonl")),
                &std::env::temp_dir().to_string_lossy(),
            )
            .unwrap();
        }
        let hold = DaemonHold::new(
            dir.clone(),
            agent.clone(),
            vec![sessions.clone(), dir.join("custom")],
        );
        (dir, agent, hold)
    }

    #[test]
    fn the_status_payload_has_the_documented_field_set() {
        let (dir, agent, hold) = hold_with_sessions("payload", 2);
        // ping: the liveness echo (D27).
        let ping = handle(&hold, Request::new("ping", json!({})));
        assert!(ping.success);
        assert_eq!(
            ping.data,
            Some(json!({"pong": true, "pid": std::process::id()}))
        );
        // status: every documented field, right shape, right values.
        let st = handle(&hold, Request::new("status", json!({})));
        assert!(st.success);
        let d = st.data.unwrap();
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
            assert!(d.get(key).is_some(), "the payload lacks {key}: {d}");
        }
        assert_eq!(d["version"], json!(env!("CARGO_PKG_VERSION")));
        assert_eq!(d["pid"], json!(std::process::id()));
        assert!(d["uptime_s"].as_f64().unwrap() >= 0.0);
        assert_eq!(PathBuf::from(d["data_dir"].as_str().unwrap()), dir);
        assert_eq!(PathBuf::from(d["agent_dir"].as_str().unwrap()), agent);
        // store_path = the primary root; store_roots = every root scanned;
        // session_count spans them (2 real files in the first root).
        assert_eq!(
            PathBuf::from(d["store_path"].as_str().unwrap()),
            agent.join("sessions")
        );
        assert_eq!(d["store_roots"].as_array().unwrap().len(), 2);
        assert_eq!(d["session_count"], json!(2));
        // The unknown command (the control surface stays E7S5): typed error.
        let un = handle(&hold, Request::new("restart", json!({})));
        assert!(!un.success);
        assert!(un.error.unwrap().contains("unknown command restart"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_session_count_follows_the_store() {
        // The store is read on demand (JSONL v3 on disk — D26b): a session
        // written after the hold still counts.
        let (dir, agent, hold) = hold_with_sessions("count", 0);
        let payload = hold.status_payload();
        assert_eq!(payload["session_count"], json!(0));
        Session::create(agent.join("sessions").join("late.jsonl"), "/tmp").unwrap();
        assert_eq!(hold.status_payload()["session_count"], json!(1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overlapping_store_roots_do_not_double_the_session_count() {
        // The serve() root construction: `listing_roots` + the daemon's
        // dedup. A custom sessionDir pointing at the default root (the
        // same path, a trailing-slash variant, or a symlink to it) must
        // not collect the same files twice (session_count would report
        // 2× the real number).
        let dir = temp_dir("overlap");
        let agent = dir.join("agent");
        let sessions = agent.join("sessions");
        for i in 0..2 {
            Session::create(sessions.join(format!("s{i}.jsonl")), "/tmp").unwrap();
        }
        let count = |roots: Vec<PathBuf>| -> Value {
            let hold = DaemonHold::new(dir.clone(), agent.clone(), roots);
            hold.status_payload()["session_count"].clone()
        };
        // custom == default: one root survives (the default first),
        // count 2 — not 4.
        let roots = dedup_store_roots(crate::cli::listing_roots(
            &agent,
            Some(sessions.to_str().unwrap()),
        ));
        assert_eq!(roots, vec![sessions.clone()]);
        assert_eq!(count(roots), json!(2));
        // A trailing-slash variant of the default: canonicalize resolves
        // both to the same root.
        let slashed = format!("{}/", sessions.display());
        let roots = dedup_store_roots(crate::cli::listing_roots(&agent, Some(slashed.as_str())));
        assert_eq!(roots, vec![sessions.clone()]);
        assert_eq!(count(roots), json!(2));
        // A symlink to the default: the same resolution.
        #[cfg(unix)]
        {
            let link = dir.join("sessions-link");
            std::os::unix::fs::symlink(&sessions, &link).unwrap();
            let roots = dedup_store_roots(crate::cli::listing_roots(
                &agent,
                Some(link.to_str().unwrap()),
            ));
            assert_eq!(roots, vec![sessions.clone()]);
            assert_eq!(count(roots), json!(2));
        }
        // A genuinely different root is KEPT (no over-dedup): 2 + 1 files.
        let custom = dir.join("custom");
        Session::create(custom.join("c.jsonl"), "/tmp").unwrap();
        let roots = dedup_store_roots(crate::cli::listing_roots(
            &agent,
            Some(custom.to_str().unwrap()),
        ));
        assert_eq!(roots, vec![sessions.clone(), custom.clone()]);
        assert_eq!(count(roots), json!(3));
        // canonicalize failure (a non-existent root) keeps the original
        // spelling — the listing skips it, so the count is unaffected.
        let missing = dir.join("missing");
        let roots = dedup_store_roots(crate::cli::listing_roots(
            &agent,
            Some(missing.to_str().unwrap()),
        ));
        assert_eq!(roots, vec![sessions.clone(), missing.clone()]);
        assert_eq!(count(roots), json!(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_status_client_formats_human_readable() {
        let payload = json!({
            "version": "9.9.9",
            "pid": 1234,
            "uptime_s": 42.5,
            "data_dir": "/data/dir",
            "agent_dir": "/agent/dir",
            "store_path": "/agent/dir/sessions",
            "store_roots": ["/agent/dir/sessions"],
            "session_count": 3,
        });
        let out = format_status_human(&payload);
        assert!(out.starts_with("running\n"), "the p4 shape: {out}");
        for label in [
            "version",
            "pid",
            "uptime",
            "data dir",
            "agent dir",
            "store",
            "sessions",
        ] {
            assert!(out.contains(label), "the row lacks {label}: {out}");
        }
        assert!(out.contains("1234"), "the pid value: {out}");
        assert!(out.contains("42.5 s"), "the uptime value: {out}");
        assert!(
            out.contains("/agent/dir/sessions"),
            "the store value: {out}"
        );
        // The extra-roots row only with more than one root.
        assert!(!out.contains("store roots"), "single root: {out}");
        let mut two = payload.clone();
        two["store_roots"] = json!(["/a", "/b"]);
        assert!(format_status_human(&two).contains("store roots"));
        // A missing field renders as `-` (visible, not hidden).
        assert!(format_status_human(&json!({})).contains("-"));
    }

    #[test]
    fn a_second_serve_sees_the_held_channel() {
        // The lock-error path: the first take holds, the second sees
        // `Held` — and the refusal message the serve path prints names
        // the data dir (the p4 "another server runs on" shape).
        let dir = temp_dir("held");
        let _channel = match ServerChannel::take(&dir).unwrap() {
            Take::Taken(channel) => channel,
            Take::Held => panic!("a free dir takes"),
        };
        assert!(
            matches!(ServerChannel::take(&dir).unwrap(), Take::Held),
            "the second take sees the live holder"
        );
        let msg = already_running_message(&dir);
        assert!(msg.contains("already runs"), "the message: {msg}");
        assert!(msg.contains(&dir.display().to_string()), "{msg}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_graceful_shutdown_releases_the_lock() {
        // stop() ends the serve loop; release() then removes the lock
        // (the graceful-shutdown order the serve path runs — idempotent,
        // the drop repeats it). POSIX: the socket file is gone. Windows:
        // the pipe's name is free for the next take (the kernel owns it).
        let dir = temp_dir("release");
        let channel = Arc::new(match ServerChannel::take(&dir).unwrap() {
            Take::Taken(channel) => channel,
            Take::Held => panic!("take"),
        });
        let path = channel.path().to_path_buf();
        let serve_channel = Arc::clone(&channel);
        let loop_thread = std::thread::spawn(move || {
            serve_channel
                .serve(|req| Response::ok(req.id, "ping", None))
                .unwrap();
        });
        // The stop wake is a self-connect — the loop must be accepting.
        std::thread::sleep(Duration::from_millis(100));
        channel.stop();
        loop_thread.join().unwrap();
        channel.release();
        #[cfg(unix)]
        assert!(
            !path.exists(),
            "the graceful shutdown released the lock (the socket file is gone)"
        );
        #[cfg(windows)]
        assert!(
            matches!(ServerChannel::take(&dir).unwrap(), Take::Taken(_)),
            "the pipe's name is free for the next take"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_argument_parsing_covers_the_surface() {
        // serve: the three options + --help + the typed unknown argument.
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
        let parsed = parse_serve_args(&args).unwrap().unwrap();
        assert_eq!(parsed.data_dir, Some(PathBuf::from("/d")));
        assert_eq!(parsed.agent_dir, Some(PathBuf::from("/a")));
        assert_eq!(parsed.session_dir.as_deref(), Some("/s"));
        assert!(parse_serve_args(&["--help".to_string()]).unwrap().is_none());
        assert!(parse_serve_args(&["--nope".to_string()]).is_err());
        assert!(parse_serve_args(&["--data-dir".to_string()]).is_err()); // missing value
                                                                         // status: --data-dir + --json + --help + the typed rejection.
        let parsed = parse_status_args(&[
            "--data-dir".to_string(),
            "/d".to_string(),
            "--json".to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(parsed.data_dir, Some(PathBuf::from("/d")));
        assert!(parsed.json);
        assert!(parse_status_args(&["--help".to_string()])
            .unwrap()
            .is_none());
        assert!(parse_status_args(&["start".to_string()]).is_err());
    }
}
