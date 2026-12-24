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
//! channel with a handler answering `ping` + `status` (D27) and (since
//! E7S4) running the worker lifecycle (see below).
//! `pi-rust status` is the client: it asks the running server and prints
//! the answer (human-readable, or `--json` passthrough).
//!
//! **Lifecycle (D29):** `serve` runs FOREGROUND — no daemonizing, no
//! detach, no supervisor (that is E7S3); the worker lifecycle is E7S4
//! (D26a — see below), the control CLI (`start/stop/restart/list/paths`)
//! is E7S5 ([`crate::server_control`] — it wraps `serve`/`supervise`;
//! the channel gained `list`+`paths` for it), the file layout landed with
//! E7S6 (the canonical data dir — see below). Graceful shutdown on
//! SIGINT/SIGTERM (Windows: the console ctrl-c event) stops the serve
//! loop and releases the lock
//! ([`ServerChannel::release`](crate::server::ServerChannel::release)
//! — idempotent; the drop repeats it). A killed server's socket file is
//! stale and the next take cleans it up (the E7S1 path).
//!
//! **Worker lifecycle (E7S4 — D26a, D31/D32 open, assumed (a)/(a)):**
//! `serve` now also runs the server-side worker lifecycle
//! ([`crate::server::worker::WorkerRegistry`], the p4
//! `current-workers.ts` + runner analogue): the channel command
//! `worker.spawn {session}` spawns one worker process per session (the
//! hidden `__worker` mode of THIS binary, D31), the worker-control
//! messages (`worker.hello`/`worker.heartbeat`/`worker.event`/
//! `worker.stop`/`worker.crash`) ride the SAME channel (D32 — the
//! worker is a client of `server.sock`; no second socket), a sweeper
//! thread (every 250 ms) reaps exited children, detects + cleans up a
//! STALLED worker (p4's 30 s) and arms IDLE stops (p4's 5 min
//! `IDLE_MS`), and a crashed worker's record is removed while the
//! server + every other worker keep serving (D34 — the crash boundary;
//! the e2e is `tests/e7s4_worker.rs`). The `status` payload grows the
//! additive `workers`/`worker_count` fields (the table below). The
//! worker-control commands are the INTERNAL IPC surface (E7S4) — the
//! user-facing control CLI stays E7S5 (D27). The timing knobs are the
//! `PI_RUST_WORKER_*_MS` env vars (the worker reads the same env — one
//! setting drives both sides; documented in `crate::server::worker`).
//!
//! **Command set (D27 — open, assumed until decided):** `ping` (liveness
//! echo) + `status` as the USER-facing surface; E7S4 added the internal
//! worker-control set (`worker.spawn` + `worker.hello`/`heartbeat`/
//! `event`/`stop`/`crash` — the IPC surface, not user-facing commands);
//! E7S5 grew the user-facing set with `list` (the session listing — the
//! existing [`crate::session::list_roots`] over the daemon's store roots,
//! the `--list-sessions` field set) + `paths` (the resolved paths — the
//! E7S6 canonical layout since E7S6: the four file kinds, the config-path
//! components, the store roots, the socket and the pid-file location).
//! The control CLI that drives them ([`crate::server_control`] `start/stop/restart/list/paths`;
//! `status` stays E7S2) is E7S5 — `stop` is NOT a channel command (the
//! supervisor's pid file is the stop handle — D-2/D-4).
//!
//! **`list`/`paths` payload shapes** (the E7S5 contract, documented here
//! as the field sets grow):
//!
//! - `list`: a JSON ARRAY of session objects — one per session file
//!   under the store roots, the `--list-sessions` NDJSON row's field set
//!   (`file`, `id`, `cwd`, `name`, `parentSession`, `updated`,
//!   `entries`; D-5 — the existing listing's shape, most recently
//!   modified first).
//! - `paths`: an object — `data_dir`, `agent_dir` (the CONFIG kind —
//!   the agent dir, M-2), `state_dir` + `cache_dir` (the STATE/CACHE
//!   kinds — mapped + reported, NOT created, M-3 — the E7S6 layout;
//!   null when home cannot be resolved — a HOME-less `--data-dir` run
//!   degrades the REPORTED kinds, bug-round-1 #4),
//!   `settings_path` (`<agent_dir>/settings.json`), `mcp_path`
//!   (`<agent_dir>/mcp.json`), `auth_path` (`<agent_dir>/auth.json`),
//!   `store_path` (the primary root), `store_roots` (every root scanned),
//!   `socket` (`<data_dir>/server.sock` — the channel's LOGICAL path; on
//!   Windows the pipe name's hash input, the E7S1 posture — an over-long
//!   POSIX socket binds through the E7S6 short link, the link is an
//!   implementation detail the logical path outlives) and `pid_file`
//!   (`<data_dir>/supervisor.pid` — the supervisor's stop-handle
//!   LOCATION; the file exists only under supervision).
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
//! | `state_dir`     | string/null | the STATE kind (E7S6 — mapped, not created; null under the HOME-less degradation — bug-round-1 #4) |
//! | `cache_dir`     | string/null | the CACHE kind (E7S6 — mapped, not created; null under the same degradation) |
//! | `store_path`    | string     | the primary session-store root (`store_roots[0]`, the default `<agent_dir>/sessions`) |
//! | `store_roots`   | string[]   | every session-store root scanned (default + a settings/flag `sessionDir`; overlapping roots deduped — see `dedup_store_roots`) |
//! | `session_count` | number     | session files under the roots (JSONL v3, D26b)    |
//! | `workers`       | object[]   | the live workers (E7S4): `{session, pid, incarnation, status[, reason]}` per tracked worker — the p4 `current-workers` view; terminal records are removed by the sweeper (D34 cleanup) |
//! | `worker_count`  | number     | the live-worker count (the `workers` array's length) |
//!
//! **Data dir (E7S6 — canonical):** without `--data-dir`, the channel's
//! data dir is the DATA kind of the canonical layout ([`layout`] — the
//! family folder `pi-rust` under the platform's data root: the E7S6
//! replacement of the provisional E7S1 resolution, which never shipped).
//! The E7S1 short-path caveat is gone: an over-long socket binds through
//! the E7S6 short link ([`crate::server::shortlink`]). `--data-dir`
//! exists on both subcommands so a test/development run never touches
//! the real home dir (the e2e drives it).
//!
//! **Out of this story (per the epic — E7S2's own scope note):**
//! supervisor/detach/backoff (E7S3), the control CLI (E7S5 — landed;
//! the daemon's part of it is the `list`/`paths` handlers above),
//! file-layout rework (E7S6), the session-store bridge (E7S7). Session/
//! worker spawning + IPC WAS out of E7S2 (the daemon's hold is lean,
//! D28) — it landed with E7S4 (the worker lifecycle above); the pi-rust
//! core becomes the managed work object there.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::server::framing::{Request, Response};
use crate::server::worker::{WorkerKnobs, WorkerRegistry, SWEEP_CYCLE};
use crate::server::{exchange, socket_path, Exchange, Layout, ServerChannel, Take};

/// How long the `status` client waits for the server's answer (one
/// deadline for write + answer — the E7S1 `exchange` rule; p4's one
/// `ASK_MS` shape).
const STATUS_ASK_TIMEOUT: Duration = Duration::from_secs(5);

const SERVE_HELP: &str = "\
Usage: pi-rust serve [options]

Run the pi-rust server daemon in the foreground (E7S2, D29): it takes the
server socket lock (single instance), holds the session store + agent dir
(D28), answers `ping`/`status` over the channel (D27) and runs the
worker lifecycle (E7S4 — D26a): one worker process per session
(`worker.spawn` over the channel), idle-stop, crash cleanup (the server
keeps serving). Stop it with SIGINT/SIGTERM (Windows: ctrl-c) — the
graceful shutdown releases the lock. The control CLI
(start/stop/restart/list/paths) drives it (E7S5).

Options:
  --data-dir <dir>     the private data dir holding server.sock (default: the
                       canonical data dir — the platform data root/pi-rust,
                       E7S6)
  --agent-dir <dir>    the agent dir (default: $PI_CODING_AGENT_DIR or ~/.pi/agent)
  --session-dir <dir>  session-store override (precedence: flag > env > settings)
  --help, -h           show this help

Worker timing knobs (env — E7S4; the workers read the same env):
  PI_RUST_WORKER_HEARTBEAT_MS (5000) · PI_RUST_WORKER_STALL_MS (30000) ·
  PI_RUST_WORKER_IDLE_MS (300000) · PI_RUST_WORKER_SERVER_SILENCE_MS (300000)";

const STATUS_HELP: &str = "\
Usage: pi-rust status [options]

Ask the running pi-rust server for its status (E7S2): connects to the
data dir's server.sock and prints the server's status answer (human-
readable, or --json passthrough). Exit 1 when no server runs.

Options:
  --data-dir <dir>  the data dir whose server.sock answers (default: the
                    canonical data dir — the platform data root/pi-rust,
                    E7S6)
  --json            print the status payload as JSON
  --help, -h        show this help";

// ── the managed-object hold (D28) ───────────────────────────────────────

/// The daemon's managed objects (D28 — lean hold): the canonical file
/// layout (E7S6 — the four kinds; `config` is the managed agent dir)
/// and the session store's roots, plus the daemon's identity (pid, start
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
    /// The canonical layout (E7S6): `config` = the agent dir, `data` =
    /// the private data dir holding `server.sock` (+ `supervisor.pid`),
    /// `state`/`cache` mapped + reported, NOT created (M-3).
    layout: Layout,
    /// The session-store roots scanned for `session_count` (the default
    /// `<agent_dir>/sessions` first, then a settings/flag `sessionDir`).
    store_roots: Vec<PathBuf>,
}

impl DaemonHold {
    /// A hold over the given layout/roots, started now.
    pub fn new(layout: Layout, store_roots: Vec<PathBuf>) -> Self {
        DaemonHold {
            started: Instant::now(),
            pid: std::process::id(),
            layout,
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
            "data_dir": self.layout.data.display().to_string(),
            "agent_dir": self.layout.config.display().to_string(),
            // The E7S6 kinds: null when home cannot be resolved (a
            // HOME-less `--data-dir` run degrades the REPORTED kinds —
            // bug-round-1 #4; the human form renders `-`).
            "state_dir": self
                .layout
                .state
                .as_ref()
                .map(|p| p.display().to_string()),
            "cache_dir": self
                .layout
                .cache
                .as_ref()
                .map(|p| p.display().to_string()),
            "store_path": self.store_roots.first().map(|p| p.display().to_string()),
            "store_roots": self.store_roots.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "session_count": crate::session::list_roots(&self.store_roots).len(),
        })
    }

    /// The `list` payload (E7S5 — the D27 command set's growth): a JSON
    /// ARRAY of session objects — the `--list-sessions` NDJSON row's
    /// field set (`file`/`id`/`cwd`/`name`/`parentSession`/`updated`/
    /// `entries` — D-5: the existing listing's shape, most recently
    /// modified first), read on demand through the SAME listing
    /// (unreadable/unparseable files skipped there — the `status`
    /// payload's rule, one source for both counts).
    pub fn sessions_payload(&self) -> Value {
        json!(crate::session::list_roots(&self.store_roots)
            .iter()
            .map(|s| json!({
                "file": s.path.to_string_lossy(),
                "id": s.id,
                "cwd": s.cwd,
                "name": s.name,
                "parentSession": s.parent_session,
                "updated": s.updated,
                "entries": s.entries,
            }))
            .collect::<Vec<_>>())
    }

    /// The `paths` payload (E7S5 + E7S6): the resolved paths AS THE
    /// DAEMON RESOLVES THEM — the canonical layout (E7S6): the four file
    /// kinds (the DATA dir, the CONFIG kind = the agent dir, the STATE
    /// and CACHE kinds — mapped + reported, NOT created, M-3), the
    /// config-path components (`settings.json`/`mcp.json`/`auth.json`
    /// under the agent dir — the files the config/auth code reads), the
    /// store roots, the socket path (the channel's LOGICAL path — on
    /// Windows the pipe name's hash input, the E7S1 posture; an
    /// over-long POSIX socket binds through the E7S6 short link — the
    /// logical path is what the link outlives) and the pid-file LOCATION
    /// (`<data_dir>/supervisor.pid` — the supervisor's stop handle; the
    /// file exists only under supervision).
    pub fn paths_payload(&self) -> Value {
        json!({
            "data_dir": self.layout.data.display().to_string(),
            "agent_dir": self.layout.config.display().to_string(),
            // Null under the same degradation as `status`'s kinds.
            "state_dir": self
                .layout
                .state
                .as_ref()
                .map(|p| p.display().to_string()),
            "cache_dir": self
                .layout
                .cache
                .as_ref()
                .map(|p| p.display().to_string()),
            "settings_path": self.layout.config.join("settings.json").display().to_string(),
            "mcp_path": self.layout.config.join("mcp.json").display().to_string(),
            "auth_path": self.layout.config.join("auth.json").display().to_string(),
            "store_path": self.store_roots.first().map(|p| p.display().to_string()),
            "store_roots": self.store_roots.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "socket": crate::server::socket_path(&self.layout.data).display().to_string(),
            "pid_file": crate::server_supervisor::supervisor_pid_path(&self.layout.data).display().to_string(),
        })
    }
}

/// Milliseconds of precision for the uptime seconds (the payload stays
/// stable-looking; sub-ms floats would churn every answer).
fn round_ms(secs: f64) -> f64 {
    (secs * 1000.0).round() / 1000.0
}

/// The channel handler (D27: `ping` + `status`; E7S5: `list` + `paths`
/// — the user-facing control surface's queries; E7S4: the worker-control
/// commands + `worker.spawn` — the internal IPC surface; anything else
/// is a typed unknown-command error).
fn handle(daemon: &DaemonHold, workers: &WorkerRegistry, req: Request) -> Response {
    match req.command.as_str() {
        "ping" => Response::ok(req.id, "ping", Some(json!({"pong": true, "pid": daemon.pid}))),
        "status" => {
            // The E7S2 payload + the E7S4 worker fields (additive —
            // the documented field set grows, never shrinks).
            let mut payload = daemon.status_payload();
            payload["workers"] = workers.workers_payload();
            payload["worker_count"] = json!(workers.worker_count());
            Response::ok(req.id, "status", Some(payload))
        }
        // E7S5: the control CLI's queries — the session listing (the
        // existing listing over the daemon's store roots) + the resolved
        // paths (the canonical E7S6 layout — the daemon's own hold).
        "list" => Response::ok(req.id, "list", Some(daemon.sessions_payload())),
        "paths" => Response::ok(req.id, "paths", Some(daemon.paths_payload())),
        "worker.spawn" => match param_str(&req, "session") {
            Ok(session) => match workers.spawn(&session) {
                Ok(spawned) => Response::ok(
                    req.id,
                    "worker.spawn",
                    Some(json!({
                        "session": spawned.session,
                        "pid": spawned.pid,
                        "incarnation": spawned.incarnation,
                    })),
                ),
                Err(e) => Response::err(req.id, "worker.spawn", format!("{e:#}")),
            },
            Err(e) => Response::err(req.id, "worker.spawn", format!("{e:#}")),
        },
        "worker.hello" => match (param_str(&req, "session"), param_u32(&req, "pid")) {
            (Ok(session), Ok(pid)) => match workers.hello(&session, pid) {
                Ok(incarnation) => Response::ok(
                    req.id,
                    "worker.hello",
                    Some(json!({"incarnation": incarnation})),
                ),
                Err(e) => Response::err(req.id, "worker.hello", format!("{e:#}")),
            },
            (Err(e), _) | (_, Err(e)) => Response::err(req.id, "worker.hello", format!("{e:#}")),
        },
        "worker.heartbeat" => match (param_str(&req, "session"), param_u32(&req, "pid")) {
            (Ok(session), Ok(pid)) => match workers.heartbeat(&session, pid) {
                Ok(hb) => Response::ok(
                    req.id,
                    "worker.heartbeat",
                    Some(json!({"stop": hb.stop, "reason": hb.reason})),
                ),
                Err(e) => Response::err(req.id, "worker.heartbeat", format!("{e:#}")),
            },
            (Err(e), _) | (_, Err(e)) => {
                Response::err(req.id, "worker.heartbeat", format!("{e:#}"))
            }
        },
        "worker.event" => match (param_str(&req, "session"), param_u32(&req, "pid"), param_str(&req, "event")) {
            (Ok(session), Ok(pid), Ok(event)) => {
                let detail = req.params.get("detail").cloned();
                match workers.event(&session, pid, &event, detail.as_ref()) {
                    Ok(()) => Response::ok(req.id, "worker.event", Some(json!({"ok": true}))),
                    Err(e) => Response::err(req.id, "worker.event", format!("{e:#}")),
                }
            }
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                Response::err(req.id, "worker.event", format!("{e:#}"))
            }
        },
        "worker.stop" => match (param_str(&req, "session"), param_u32(&req, "pid"), param_str(&req, "reason")) {
            (Ok(session), Ok(pid), Ok(reason)) => {
                match workers.closed(&session, pid, &reason) {
                    Ok(()) => Response::ok(req.id, "worker.stop", Some(json!({"ok": true}))),
                    Err(e) => Response::err(req.id, "worker.stop", format!("{e:#}")),
                }
            }
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                Response::err(req.id, "worker.stop", format!("{e:#}"))
            }
        },
        "worker.crash" => match (param_str(&req, "session"), param_u32(&req, "pid"), param_str(&req, "error")) {
            (Ok(session), Ok(pid), Ok(error)) => {
                match workers.crash(&session, pid, &error) {
                    Ok(()) => Response::ok(req.id, "worker.crash", Some(json!({"ok": true}))),
                    Err(e) => Response::err(req.id, "worker.crash", format!("{e:#}")),
                }
            }
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                Response::err(req.id, "worker.crash", format!("{e:#}"))
            }
        },
        other => Response::err(
            req.id,
            other,
            format!("unknown command {other} — the server answers ping, status, list, paths and the worker-control set"),
        ),
    }
}

/// A required string param (a typed error when absent/not a string —
/// the worker-control commands' trust shape: the channel is the 0700
/// data dir's, but a malformed request is a typed refusal, never a
/// panic).
fn param_str(req: &Request, key: &str) -> Result<String> {
    req.params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .with_context(|| format!("{key} is required (a non-empty string)"))
}

/// A required numeric param (pid — a typed error when absent/not a
/// number).
fn param_u32(req: &Request, key: &str) -> Result<u32> {
    req.params
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .with_context(|| format!("{key} is required (a pid)"))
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
    // The data dir (E7S6 — canonical): --data-dir WINS, else the
    // layout's DATA kind (the platform data root/pi-rust; the take
    // creates it privately, 0700 — the E7S6 home/root refusals apply).
    // The daemon reports the FULL layout (the E7S5 `paths` contract):
    // the override moves the DATA kind alone; state/cache stay canonical
    // (nothing creates or reads them — M-3).
    //
    // The resolution is LAZY (bug-round-1 #4): with --data-dir present,
    // home is NOT hard-required — a stripped-env run (systemd/cron) must
    // serve on its explicit dir (pre-E7S6 the provisional resolver ran
    // only in the flag-ABSENT arm; an eager `resolve` here regressed
    // that, and the managed `start` flow surfaced it as a misleading
    // "refusing to start a build that will not start"). With the flag,
    // state/cache resolve best-effort and DEGRADE (None — the reporters
    // render them null/`-`) when home is unset; without the flag, the
    // resolution is required exactly as before (the error propagates).
    let (data_dir, state, cache) = match parsed.data_dir {
        Some(d) => {
            let best_effort = crate::server::layout::resolve(&agent_dir).ok();
            (
                d,
                best_effort.as_ref().and_then(|l| l.state.clone()),
                best_effort.as_ref().and_then(|l| l.cache.clone()),
            )
        }
        None => {
            let resolved = crate::server::layout::resolve(&agent_dir)?;
            (resolved.data, resolved.state, resolved.cache)
        }
    };
    let layout = Layout {
        config: agent_dir.clone(),
        data: data_dir.clone(),
        state,
        cache,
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
    let daemon = Arc::new(DaemonHold::new(layout, store_roots));
    // The worker lifecycle (E7S4 — D26a): the registry (spawn/track/
    // stop/cleanup) + the sweeper thread (reap exits, detect stalls,
    // arm idle stops — every SWEEP_CYCLE). The knobs come from the same
    // env the workers read (one setting drives both sides).
    let knobs = WorkerKnobs::from_env();
    let workers = Arc::new(WorkerRegistry::new(
        data_dir.clone(),
        agent_dir.clone(),
        knobs,
    ));
    let sweeper_workers = Arc::clone(&workers);
    let sweeper_stop = Arc::new(AtomicBool::new(false));
    let sweeper_flag = Arc::clone(&sweeper_stop);
    let sweeper = std::thread::Builder::new()
        .name("worker-sweeper".to_string())
        .spawn(move || {
            while !sweeper_flag.load(Ordering::SeqCst) {
                sweeper_workers.sweep();
                std::thread::sleep(SWEEP_CYCLE);
            }
        })
        .context("spawning the worker sweeper thread")?;
    crate::corelog::line(&format!(
        "[core] server: serving on {} (pid {}, agent dir {}, {} session-store root(s), worker lifecycle on)",
        channel.path().display(),
        daemon.pid,
        agent_dir.display(),
        daemon.status_store_root_count()
    ));
    // Graceful shutdown (D29 foreground): SIGINT/SIGTERM (Windows:
    // ctrl-c) stops the serve loop; the shutdown releases the lock after
    // the loop ends (the p4 order — the socket closes last). The workers
    // go with the server (E7S4 — the lean shutdown: a SUPERVISED stop
    // reaches them anyway, they joined the serve process group and trap
    // SIGTERM themselves; the graceful worker-stop-on-server-close is a
    // documented follow-up, the report).
    let stopper_channel = Arc::clone(&channel);
    let stopper_workers = Arc::clone(&workers);
    let stopper = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        stopper_workers.shutdown();
        stopper_channel.stop();
    });
    let serve_channel = Arc::clone(&channel);
    let serve_daemon = Arc::clone(&daemon);
    let serve_workers = Arc::clone(&workers);
    let served = tokio::task::spawn_blocking(move || {
        serve_channel.serve(move |req| handle(&serve_daemon, &serve_workers, req))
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
    // The sweeper stops and is joined (the JoinHandle's drop joins — at
    // most one cycle, SWEEP_CYCLE); the workers are killed (their locks
    // release at exit — the kernel holds them, E7S4).
    sweeper_stop.store(true, Ordering::SeqCst);
    drop(sweeper);
    workers.shutdown();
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
    let data_dir = crate::server::layout::data_dir_for(parsed.data_dir)?;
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
    // The E7S6 layout kinds (additive rows — state/cache are mapped +
    // reported, not created; the `paths` command carries the same set).
    out.push_str(&row("state", text("state_dir")));
    out.push_str(&row("cache", text("cache_dir")));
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

    /// A registry over fresh dirs (the worker-lifecycle unit tests —
    /// no process is spawned through it here; the e2e does that).
    fn test_registry(dir: &Path, agent: &Path) -> WorkerRegistry {
        WorkerRegistry::new(
            dir.to_path_buf(),
            agent.to_path_buf(),
            WorkerKnobs::default(),
        )
    }

    /// A SHORT temp dir on purpose (the E7S1 rule — the data dir +
    /// `/server.sock` + the take's temporary name must fit the
    /// socket-path limit for a DIRECT bind; the E7S6 short link covers
    /// deep dirs, but these unit tests keep the short shape — no
    /// link-folder env to manage at this level; the e2e drives the
    /// deep case).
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
    /// store written through the real v3 writer — D26b). The layout is
    /// the canonical shape over the temp dirs (E7S6 — `config` = the
    /// agent dir, `data`/`state`/`cache` the kind roots; the state/cache
    /// roots need not exist — mapped + reported, not created, M-3).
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
            Layout {
                config: agent.clone(),
                data: dir.clone(),
                state: Some(dir.join("state")),
                cache: Some(dir.join("cache")),
            },
            vec![sessions.clone(), dir.join("custom")],
        );
        (dir, agent, hold)
    }

    #[test]
    fn the_status_payload_has_the_documented_field_set() {
        let (dir, agent, hold) = hold_with_sessions("payload", 2);
        let workers = test_registry(&dir, &agent);
        // ping: the liveness echo (D27).
        let ping = handle(&hold, &workers, Request::new("ping", json!({})));
        assert!(ping.success);
        assert_eq!(
            ping.data,
            Some(json!({"pong": true, "pid": std::process::id()}))
        );
        // status: every documented field, right shape, right values.
        let st = handle(&hold, &workers, Request::new("status", json!({})));
        assert!(st.success);
        let d = st.data.unwrap();
        for key in [
            "version",
            "pid",
            "uptime_s",
            "data_dir",
            "agent_dir",
            "state_dir",
            "cache_dir",
            "store_path",
            "store_roots",
            "session_count",
            "workers",
            "worker_count",
        ] {
            assert!(d.get(key).is_some(), "the payload lacks {key}: {d}");
        }
        // The E7S4 worker fields (additive — an idle server has none).
        assert_eq!(d["workers"], json!([]));
        assert_eq!(d["worker_count"], json!(0));
        assert_eq!(d["version"], json!(env!("CARGO_PKG_VERSION")));
        assert_eq!(d["pid"], json!(std::process::id()));
        assert!(d["uptime_s"].as_f64().unwrap() >= 0.0);
        assert_eq!(PathBuf::from(d["data_dir"].as_str().unwrap()), dir);
        assert_eq!(PathBuf::from(d["agent_dir"].as_str().unwrap()), agent);
        // The E7S6 layout kinds (the hold's own roots — mapped +
        // reported, not created).
        assert_eq!(
            PathBuf::from(d["state_dir"].as_str().unwrap()),
            dir.join("state")
        );
        assert_eq!(
            PathBuf::from(d["cache_dir"].as_str().unwrap()),
            dir.join("cache")
        );
        // store_path = the primary root; store_roots = every root scanned;
        // session_count spans them (2 real files in the first root).
        assert_eq!(
            PathBuf::from(d["store_path"].as_str().unwrap()),
            agent.join("sessions")
        );
        assert_eq!(d["store_roots"].as_array().unwrap().len(), 2);
        assert_eq!(d["session_count"], json!(2));
        // The unknown command (the control surface stays E7S5): typed error.
        let un = handle(&hold, &workers, Request::new("restart", json!({})));
        assert!(!un.success);
        assert!(un.error.unwrap().contains("unknown command restart"));
        // The worker-control commands validate their params (typed
        // errors — no panics on a malformed request).
        for cmd in [
            "worker.hello",
            "worker.heartbeat",
            "worker.event",
            "worker.stop",
            "worker.crash",
        ] {
            let bad = handle(&hold, &workers, Request::new(cmd, json!({})));
            assert!(!bad.success, "{cmd} without params is a typed error");
            let err = bad.error.unwrap();
            assert!(err.contains("required"), "{cmd}: {err:?}");
        }
        // worker.spawn with an invalid session id (the trust boundary).
        let bad = handle(
            &hold,
            &workers,
            Request::new("worker.spawn", json!({"session": "../escape"})),
        );
        assert!(!bad.success);
        assert!(bad.error.unwrap().contains("no valid session id"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_list_and_paths_handlers_answer_the_control_surface() {
        // E7S5: the D27 set's growth — `list` + `paths` over the same
        // hold (the e2e drives them through the real channel).
        let (dir, agent, hold) = hold_with_sessions("e7s5", 2);
        let workers = test_registry(&dir, &agent);
        // list: the array of the --list-sessions field set (2 real
        // files — the store written through the v3 writer).
        let list = handle(&hold, &workers, Request::new("list", json!({})));
        assert!(list.success);
        let arr = list.data.unwrap().as_array().expect("array").clone();
        assert_eq!(arr.len(), 2);
        for s in &arr {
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
        // The count matches the status payload's (one listing source —
        // the same `list_roots` call backs both).
        let st = handle(&hold, &workers, Request::new("status", json!({})));
        assert_eq!(st.data.unwrap()["session_count"], json!(arr.len()));
        // paths: the resolved set — the canonical E7S6 layout (the four
        // kinds + the config-path components + the store + the socket +
        // the pid-file location).
        let paths = handle(&hold, &workers, Request::new("paths", json!({})));
        assert!(paths.success);
        let p = paths.data.unwrap();
        for key in [
            "data_dir",
            "agent_dir",
            "state_dir",
            "cache_dir",
            "settings_path",
            "mcp_path",
            "auth_path",
            "store_path",
            "store_roots",
            "socket",
            "pid_file",
        ] {
            assert!(p.get(key).is_some(), "the payload lacks {key}: {p}");
        }
        assert_eq!(PathBuf::from(p["data_dir"].as_str().unwrap()), dir);
        assert_eq!(PathBuf::from(p["agent_dir"].as_str().unwrap()), agent);
        assert_eq!(
            PathBuf::from(p["state_dir"].as_str().unwrap()),
            dir.join("state")
        );
        assert_eq!(
            PathBuf::from(p["cache_dir"].as_str().unwrap()),
            dir.join("cache")
        );
        assert_eq!(
            PathBuf::from(p["socket"].as_str().unwrap()),
            dir.join("server.sock")
        );
        assert_eq!(
            PathBuf::from(p["pid_file"].as_str().unwrap()),
            dir.join("supervisor.pid")
        );
        assert_eq!(
            PathBuf::from(p["settings_path"].as_str().unwrap()),
            agent.join("settings.json")
        );
        assert_eq!(
            PathBuf::from(p["auth_path"].as_str().unwrap()),
            agent.join("auth.json")
        );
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
            let hold = DaemonHold::new(
                Layout {
                    config: agent.clone(),
                    data: dir.clone(),
                    state: Some(dir.join("state")),
                    cache: Some(dir.join("cache")),
                },
                roots,
            );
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
            "state_dir": "/state/dir",
            "cache_dir": "/cache/dir",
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
            "state",
            "cache",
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
        assert!(out.contains("/state/dir"), "the state value: {out}");
        assert!(out.contains("/cache/dir"), "the cache value: {out}");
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
