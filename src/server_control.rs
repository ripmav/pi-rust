//! E7S5 — `pi-rust start|stop|restart|list|paths`: the control CLI (the
//! p4 server architecture, [ADR 0008](../docs/adr/0008-p4-server-architecture.md)
//! D24 lean rust-native equivalent, Epic E7 in `docs/epics.md`) — the
//! user-facing control surface over the E7S2 daemon
//! ([`crate::server_cli`] `serve`), the E7S3 supervisor
//! ([`crate::server_supervisor`] `supervise`) and the E7S1 channel
//! ([`crate::server`]).
//!
//! **What it is (D-2):** `start`/`stop`/`restart` are PROCESS control
//! around the supervisor; `status` (E7S2) and the new `list`/`paths` are
//! CHANNEL queries. "Talking the socket" (the story AC) = the control
//! surface operates the socket-held server and verifies via the channel;
//! `stop` must work while the serve child crash-loops (the socket
//! silent), hence the supervisor's pid file (the E7S3 contract) and NOT
//! a stop channel command (D-4 — the only new channel commands are
//! `list` + `paths`, served by the daemon's own store/paths).
//!
//! **`start [--data-dir] [--agent-dir] [--session-dir]`:** refuses when
//! a server is already managed — the pid file live (covers the
//! crash-looping child: pid live, socket silent → still refuses) OR the
//! channel answers `ping` — exit 1 with the "already runs" message.
//! Otherwise it spawns `pi-rust supervise` (the current exe, the same
//! dir flags — the supervisor self-detaches; `start` stays foreground
//! and does NOT wait for the supervise process beyond the serving
//! confirmation) with stdin/stdout null and stderr INHERITED (the
//! supervised chain must outlive its spawner — a pipe owned by `start`
//! would fail every later lifecycle write; see the supervisor's module
//! docs). It then polls the channel (`ping`, 150 ms cycle, one probe's
//! 2 s deadline — the supervisor's start-check knobs) until the server
//! serves — the confirmation names the serve child's pid (the ping
//! answer's) — and exits 0. If the supervise process exits before
//! serving (the start-check refusal / a spawn failure), the exit code +
//! the reason are surfaced (the supervisor's own refusal lines went to
//! the inherited stderr) → exit 1. The poll ceiling ([`START_DEADLINE`],
//! 90 s) covers the 1/2/4/8/16 s backoff + the start-check; in practice
//! the supervisor resolves within ~35 s on the COMMON paths (it refuses,
//! serves, or gives up — the review Q5: the exotic child that stays
//! alive near the start-check timeout on every retry can push the
//! resolution past the ceiling — 6 × 30 s checks + 31 s of waits ≈
//! 211 s; the deadline message is then the safety net, and it is safe +
//! actionable: the supervisor keeps running, `pi-rust stop` reaches it).
//!
//! **`stop [--data-dir]`:** reads `<data-dir>/supervisor.pid` (the
//! supervisor's E7S5 contract — the private 0700 data dir, trust = the
//! OS user, no token). A LIVE recorded pid → the graceful stop
//! ([`request_stop`](crate::server_supervisor::request_stop): POSIX
//! SIGTERM to the supervisor — the E7S3 path, it leads the group;
//! Windows the `stop.request` file the supervisor's poller consumes —
//! a detached Windows supervisor's console is not reliably reachable
//! from another process, and the file works while the child
//! crash-loops) → a bounded wait ([`STOP_DEADLINE`]) for the supervisor
//! to be gone AND the channel released (`ping` → nobody) → exit 0.
//! No live pid file AND no server answering → exit 1 ("not running").
//! A server answering WITHOUT a live pid file (a foreground `serve`, or
//! a supervisor that died — the orphaned child) → exit 1 naming it:
//! there is no supervised process for `stop` to stop (documented
//! limit). **The pid-reuse limit:** a recorded pid reused by an
//! unrelated process reads as live — the stop then signals/writes for a
//! process that is not the supervisor: if the reused process SURVIVES
//! the ask, the bounded wait ends with the timeout message; if it dies
//! from it (or was already gone), the wait reads the dead pid + the
//! released channel and `stop` reports success having stopped nothing
//! (the review Q4 — the old "ends with the timeout message" claim was
//! accurate only for the surviving case). The window needs the OS to
//! recycle the exact pid while the data dir still holds its file —
//! documented, not solved here (the E7S1 trust model: the 0700 dir's
//! owner is the threat model's only actor). `stop` never removes the
//! pid file (the supervisor's removal + the stale-pid cleanup own that
//! — `stop` stays a reader).
//!
//! **`restart [--data-dir] [--agent-dir] [--session-dir]`:** stop (if
//! running) then start; cold → plain start; the exit code is start's.
//! A stop that FAILS (a server that will not stop) aborts with the
//! stop's reason (starting would refuse anyway). Sequential, no races
//! to solve — a single-user CLI (documented: two concurrent `restart`s
//! are the user's own race, the pid file refuses the duplicate the same
//! way `start` does).
//!
//! **`list [--data-dir] [--json]` / `paths [--data-dir] [--json]`:**
//! channel queries (the D27 command set grows with `list` + `paths` —
//! the daemon answers from its OWN hold: `list` enumerates the session
//! store through the existing [`crate::session::list_roots`] (the
//! E5S5 surface — the payload's field set mirrors the `--list-sessions`
//! CLI's NDJSON rows: file/id/cwd/name/parentSession/updated/entries,
//! D-5); `paths` answers the resolved paths — the CANONICAL E7S6 layout
//! (the four file kinds: the data dir, the agent dir as the CONFIG kind,
//! the state/cache kinds mapped + reported but NOT created; the
//! config-path components (`settings.json`/`mcp.json`/`auth.json` under
//! the agent dir), the store roots, the socket path and the pid-file
//! location). Human output: `list` = a table (the count header + aligned
//! rows), `paths` = aligned rows like `format_status_human` (D-5).
//! `--json` = the payload as one JSON line (the `status` pattern). Exit
//! 1 when no server runs (the `status` client's shapes: nobody / silent /
//! an error answer).
//!
//! **Exit codes (D-7):** 0 clean · 1 fatal/not-running/refused (the
//! repo convention — `server_cli.rs`).
//!
//! **Out of this story:** the channel `stop` command (D-2 — the pid
//! file is the stop handle; `stop` is NOT a channel command), a second
//! socket (D-3 — the pid file stands in for p4's `supervisor.sock`),
//! channel commands beyond `list` + `paths` (D-4), the E7S6 layout
//! rework, new crate dependencies (D-8 — none: std + the existing
//! tokio-free surface; the Windows pid/child calls ride the channel's
//! existing windows-sys dependency).

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::server::{exchange, socket_path, Exchange, Request};
use crate::server_supervisor::{process_alive, read_supervisor_pid, request_stop};

/// The serving poll ceiling for `start` (the scope's ~90 s: the
/// supervisor resolves within ~35 s on the COMMON paths — it refuses a
/// silent start at [`START_CHECK_TIMEOUT`
/// (`crate::server_supervisor`)], retries failed starts on the TRIES
/// schedule, or serves; the review Q5: an exotic child alive near the
/// start-check timeout on EVERY retry can exceed the ceiling (~211 s) —
/// the ceiling stays the safety net for loaded runners and that case,
/// and its message is actionable: the supervisor keeps running,
/// `pi-rust stop` reaches it).
const START_DEADLINE: Duration = Duration::from_secs(90);

/// The gap between `start`'s serving polls (the supervisor's
/// start-check cadence — the same 150 ms).
const START_POLL: Duration = Duration::from_millis(150);

/// One `ping` probe's deadline during `start`'s serving poll (a holder
/// either answers or is not there; the poll loop keeps going either way
/// — the supervisor's probe shape).
const START_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The `list`/`paths` client's answer deadline (the `status` client's
/// `STATUS_ASK_TIMEOUT` budget — one deadline for write + answer, the
/// E7S1 `exchange` rule).
const ASK_TIMEOUT: Duration = Duration::from_secs(5);

/// How long `stop` waits for the supervisor to be gone AND the channel
/// released (the supervisor's own shutdown grace is 5 s + the exit —
/// the budget is the loaded-runner posture).
const STOP_DEADLINE: Duration = Duration::from_secs(30);

/// The gap between `stop`'s wait-phase polls.
const STOP_POLL: Duration = Duration::from_millis(100);

// ── the help strings (the per-subcommand `--help` shape) ────────────────

const START_HELP: &str = "\
Usage: pi-rust start [options]

Start the pi-rust server under the supervisor (E7S5): refuses when a
server is already managed (the supervisor pid file live — covers a
crash-looping child — or the channel answers), spawns `pi-rust supervise`
(the current exe, the same dir flags; it self-detaches), and waits until
the server serves (the confirmation names the pid). Exit 0 when serving,
1 when refused or the start-check refused the build.

Options:
  --data-dir <dir>     the private data dir holding server.sock (default:
                       the canonical data dir — the platform data root/pi-rust,
                       E7S6)
  --agent-dir <dir>    the agent dir passed to the supervise child
  --session-dir <dir>  session-store override passed to the supervise child
  --help, -h           show this help";

const STOP_HELP: &str = "\
Usage: pi-rust stop [options]

Stop the supervised pi-rust server (E7S5): reads <data-dir>/supervisor.pid
and stops the supervisor gracefully — SIGTERM on POSIX (it leads the
child's process group), a stop.request file the supervisor polls on
Windows — then waits for the supervisor to be gone and the channel
released. Exit 0 when stopped, 1 when nothing runs (or a server answers
without a live supervisor pid file — it was not started under
supervision).

Options:
  --data-dir <dir>  the data dir whose server.sock + supervisor.pid it drives
                   (default: the canonical data dir — the platform data
                   root/pi-rust, E7S6)
  --help, -h        show this help";

const RESTART_HELP: &str = "\
Usage: pi-rust restart [options]

Restart the supervised pi-rust server (E7S5): stop (if running) then
start — from cold this is a plain start. The exit code is start's; a
stop that fails aborts with the stop's reason (starting would refuse
anyway). Sequential, single-user (documented — no concurrent-restart
race to solve).

Options:
  --data-dir <dir>     the private data dir holding server.sock (default:
                       the canonical data dir — the platform data root/pi-rust,
                       E7S6)
  --agent-dir <dir>    the agent dir passed to the supervise child
  --session-dir <dir>  session-store override passed to the supervise child
  --help, -h           show this help";

const LIST_HELP: &str = "\
Usage: pi-rust list [options]

Ask the running pi-rust server for its session list (E7S5): the `list`
channel command — the server enumerates its session store (the existing
listing, the `--list-sessions` field set) and answers; human table by
default, --json passthrough. Exit 1 when no server runs.

Options:
  --data-dir <dir>  the data dir whose server.sock answers (default: the
                    canonical data dir — the platform data root/pi-rust,
                    E7S6)
  --json            print the session list as JSON
  --help, -h        show this help";

const PATHS_HELP: &str = "\
Usage: pi-rust paths [options]

Ask the running pi-rust server for its resolved paths (E7S5 + E7S6): the
`paths` channel command — the server answers the canonical layout's four
file kinds (the data dir, the agent dir, the state + cache kinds —
mapped + reported, not created), the config-path components, the store
roots, the socket path and the pid-file location AS IT RESOLVES THEM.
Human aligned rows, --json passthrough. Exit 1 when no server runs.

Options:
  --data-dir <dir>  the data dir whose server.sock answers (default: the
                    canonical data dir — the platform data root/pi-rust,
                    E7S6)
  --json            print the paths payload as JSON
  --help, -h        show this help";

// ── the argument parsing (the server_cli pattern, D-6) ──────────────────

/// The parsed dir flags (start/restart — passed through to `supervise`).
#[derive(Debug, Default)]
struct ControlDirs {
    data_dir: Option<PathBuf>,
    agent_dir: Option<PathBuf>,
    session_dir: Option<String>,
}

/// The parsed query flags (list/paths — the `status` client's shape).
#[derive(Debug, Default)]
struct QueryArgs {
    data_dir: Option<PathBuf>,
    json: bool,
}

fn parse_dirs_args(args: &[String], cmd: &str) -> Result<Option<ControlDirs>> {
    let mut out = ControlDirs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--data-dir" => out.data_dir = Some(PathBuf::from(val(args, &mut i, "--data-dir")?)),
            "--agent-dir" => out.agent_dir = Some(PathBuf::from(val(args, &mut i, "--agent-dir")?)),
            "--session-dir" => out.session_dir = Some(val(args, &mut i, "--session-dir")?),
            other => bail!("{cmd}: unknown argument {other} (see pi-rust --help)"),
        }
        i += 1;
    }
    Ok(Some(out))
}

fn parse_stop_args(args: &[String]) -> Result<Option<ControlDirs>> {
    let mut out = ControlDirs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--data-dir" => out.data_dir = Some(PathBuf::from(val(args, &mut i, "--data-dir")?)),
            other => bail!("stop: unknown argument {other} (see pi-rust --help)"),
        }
        i += 1;
    }
    Ok(Some(out))
}

fn parse_query_args(args: &[String]) -> Result<Option<QueryArgs>> {
    let mut out = QueryArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--data-dir" => out.data_dir = Some(PathBuf::from(val(args, &mut i, "--data-dir")?)),
            "--json" => out.json = true,
            other => bail!("list/paths: unknown argument {other} (see pi-rust --help)"),
        }
        i += 1;
    }
    Ok(Some(out))
}

/// The value of a `--flag <value>` argument (the next one — the
/// `server_cli` rule).
fn val(args: &[String], i: &mut usize, flag: &str) -> Result<String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .with_context(|| format!("missing value for {flag}"))
}

/// The data dir: `--data-dir` or the canonical resolution (E7S6 — the
/// `layout` module's flag-vs-resolution precedence; the provisional E7S1
/// resolution it replaced never shipped).
fn resolve_data_dir(data_dir: Option<PathBuf>) -> Result<PathBuf> {
    crate::server::layout::data_dir_for(data_dir)
}

// ── start ───────────────────────────────────────────────────────────────

/// `pi-rust start` — bring up a supervised server (A1).
pub fn start(args: &[String]) -> Result<i32> {
    let Some(parsed) = parse_dirs_args(args, "start")? else {
        println!("{START_HELP}");
        return Ok(0);
    };
    run_start(&parsed)
}

/// The shared start (restart's cold path calls it too): refuse when
/// managed, spawn `supervise`, poll until serving.
fn run_start(parsed: &ControlDirs) -> Result<i32> {
    let data_dir = resolve_data_dir(parsed.data_dir.clone())?;
    // The refusal (D-2): the pid file live (covers the crash-looping
    // child — pid live, socket silent → still refuses) OR the channel
    // answering. Both are "already managed" — exit 1, clear message.
    if let Some(pid) = read_supervisor_pid(&data_dir) {
        if process_alive(pid) {
            eprintln!(
                "pi-rust: a supervised server already runs on {} (supervisor pid {pid}) — \
                 refusing to start a second one",
                data_dir.display()
            );
            return Ok(1);
        }
    }
    if channel_answers(&data_dir) {
        eprintln!(
            "pi-rust: another pi-rust server already runs on {} — refusing to start a second one",
            data_dir.display()
        );
        return Ok(1);
    }
    // The spawn: the current exe's `supervise` with the same dir flags
    // (the data dir always explicit — the supervisor resolves it once,
    // the start-check probes THAT dir's channel). Stdio: stdin/stdout
    // null, stderr INHERITED — the supervised chain must outlive this
    // process (a pipe owned by `start` would fail every later lifecycle
    // write — `eprintln!` panics on a write error — and take the server
    // down); the user sees the lifecycle lines on their terminal.
    let exe = std::env::current_exe()
        .context("resolving the current executable (the supervise child is the same binary)")?;
    let mut cmd = Command::new(exe);
    cmd.args(supervise_args(parsed, &data_dir));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut child = cmd
        .spawn()
        .context("spawning the supervise process (pi-rust supervise)")?;
    // The serving poll: `ping` answers = the chain is up (the
    // confirmation names the serve child's pid — the answer's); the
    // supervise process dying first = the start-check refused (its
    // lines went to the inherited stderr — surface the code + reason).
    let path = socket_path(&data_dir);
    let request = Request::new("ping", json!({}));
    let deadline = Instant::now() + START_DEADLINE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                eprintln!(
                    "pi-rust: the server did not come up — the supervise process exited with \
                     code {} before the server served (its refusal lines went to stderr; data \
                     dir {})",
                    status.code().unwrap_or(1),
                    data_dir.display()
                );
                return Ok(1);
            }
            Ok(None) => {}
            Err(e) => return Err(e).context("watching the supervise process"),
        }
        match exchange(&path, &request, START_PROBE_TIMEOUT) {
            // A pid-less or failed answer is NOT the confirmation (a
            // foreign/older server on the dir — keep polling; the
            // deadline is the bound; the E7S3 start-check's identity
            // rule's lean twin).
            Ok(Exchange::Answered(response))
                if response.success
                    && response
                        .data
                        .as_ref()
                        .and_then(|d| d.get("pid"))
                        .and_then(Value::as_u64)
                        .is_some() =>
            {
                let pid = response
                    .data
                    .as_ref()
                    .and_then(|d| d.get("pid"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                println!("the server serves (pid {pid})");
                return Ok(0);
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            eprintln!(
                "pi-rust: the server did not serve within {} — the supervisor keeps running; \
                 stop it with pi-rust stop",
                START_DEADLINE.as_secs()
            );
            return Ok(1);
        }
        std::thread::sleep(START_POLL);
    }
}

/// The `supervise` child's arguments: the same binary's `supervise`
/// subcommand with the dir flags (the data dir always explicit — the
/// supervisor resolves it once; the E7S3 `serve_child_args` shape's
/// twin).
fn supervise_args(parsed: &ControlDirs, data_dir: &Path) -> Vec<String> {
    let mut args = vec![
        "supervise".to_string(),
        "--data-dir".to_string(),
        data_dir.display().to_string(),
    ];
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

/// Whether the channel answers `ping` (the "already managed" probe — a
/// connect failure / nobody / a silent holder all read as "no answer";
/// the spawn path's own checks handle the exotic cases).
fn channel_answers(data_dir: &Path) -> bool {
    matches!(
        exchange(
            &socket_path(data_dir),
            &Request::new("ping", json!({})),
            ASK_TIMEOUT
        ),
        Ok(Exchange::Answered(r)) if r.success
    )
}

// ── stop ────────────────────────────────────────────────────────────────

/// `pi-rust stop` — stop the supervised server (A2).
pub fn stop(args: &[String]) -> Result<i32> {
    let Some(parsed) = parse_stop_args(args)? else {
        println!("{STOP_HELP}");
        return Ok(0);
    };
    let data_dir = resolve_data_dir(parsed.data_dir)?;
    match run_stop(&data_dir)? {
        StopOutcome::Stopped => {
            println!("the server stopped");
            Ok(0)
        }
        other => {
            if let Some(msg) = other.message(&data_dir) {
                eprintln!("{msg}");
            }
            Ok(1)
        }
    }
}

/// How a stop ended (the command's exit code + restart's branch read
/// it): stopped / nothing runs / a server answers without supervision /
/// the stop failed (the reason).
enum StopOutcome {
    /// The supervisor is gone AND the channel released.
    Stopped,
    /// No live pid file AND no server answering.
    NotRunning,
    /// A server answers, but there is no live supervisor pid file (a
    /// foreground `serve`, or a supervisor that died — the orphaned
    /// child): there is no supervised process to stop.
    Unsupervised,
    /// The stop was asked for but did not complete (the reason).
    Failed(String),
}

impl StopOutcome {
    /// The stderr message for a non-stopped outcome (None = stopped —
    /// the caller prints the confirmation).
    fn message(&self, data_dir: &Path) -> Option<String> {
        let path = socket_path(data_dir);
        match self {
            StopOutcome::Stopped => None,
            StopOutcome::NotRunning => Some(format!(
                "pi-rust: server not running — no live supervisor pid file and no server \
                 answers on {}",
                path.display()
            )),
            StopOutcome::Unsupervised => Some(format!(
                "pi-rust: a server answers on {} but there is no live supervisor pid file — \
                 it was not started under supervision (or its supervisor died); stop it where \
                 it runs",
                path.display()
            )),
            StopOutcome::Failed(why) => Some(format!("pi-rust: {why}")),
        }
    }
}

/// The stop logic (the `stop` command + restart's branch share it):
/// read the pid file → a live pid: ask it to stop + wait (bounded) for
/// the supervisor gone AND the channel released; else classify
/// (not-running / unsupervised). `stop` never removes the pid file (the
/// supervisor's removal + the stale-pid cleanup own that).
fn run_stop(data_dir: &Path) -> Result<StopOutcome> {
    let pid = match read_supervisor_pid(data_dir) {
        Some(pid) if process_alive(pid) => pid,
        // No live supervisor: a server answering is the unsupervised
        // case (documented limit — there is nothing for `stop` to
        // stop); silence is "not running".
        _ => {
            return Ok(if channel_answers(data_dir) {
                StopOutcome::Unsupervised
            } else {
                StopOutcome::NotRunning
            })
        }
    };
    // The graceful stop (POSIX: SIGTERM — the E7S3 path; Windows: the
    // stop-request file the poller consumes) — then the bounded wait.
    if let Err(e) = request_stop(data_dir, pid) {
        return Ok(StopOutcome::Failed(format!("{e:#}")));
    }
    let path = socket_path(data_dir);
    let request = Request::new("ping", json!({}));
    let deadline = Instant::now() + STOP_DEADLINE;
    loop {
        // The supervisor gone: the pid file no longer names it (the
        // clean exit's OWN removal marker — the file goes BEFORE the
        // process's last exit instructions, so this also covers the
        // zombie window: an orphaned supervisor whose reaper lags still
        // answers `kill -0` until reaped) OR the pid is dead (the belt —
        // a hard-killed supervisor's leftover file dies with the pid).
        let gone = read_supervisor_pid(data_dir) != Some(pid) || !process_alive(pid);
        let released = matches!(
            exchange(&path, &request, ASK_TIMEOUT),
            Ok(Exchange::NobodyHeld)
        );
        if gone && released {
            return Ok(StopOutcome::Stopped);
        }
        if Instant::now() >= deadline {
            return Ok(StopOutcome::Failed(if released {
                format!(
                    "the supervisor (pid {pid}) did not exit within {} s",
                    STOP_DEADLINE.as_secs()
                )
            } else {
                format!(
                    "the stop did not take within {} s — a server still answers on {}",
                    STOP_DEADLINE.as_secs(),
                    path.display()
                )
            }));
        }
        std::thread::sleep(STOP_POLL);
    }
}

// ── restart ─────────────────────────────────────────────────────────────

/// `pi-rust restart` — stop (if running) then start (A3).
pub fn restart(args: &[String]) -> Result<i32> {
    let Some(parsed) = parse_dirs_args(args, "restart")? else {
        println!("{RESTART_HELP}");
        return Ok(0);
    };
    let data_dir = resolve_data_dir(parsed.data_dir.clone())?;
    match run_stop(&data_dir)? {
        // Stopped or cold: start (the cold case is a plain start — the
        // stop classified it; the start's own refusal checks re-verify).
        StopOutcome::Stopped | StopOutcome::NotRunning => {}
        // A stop that failed (or an unsupervised server): starting
        // would refuse anyway — surface the stop's reason.
        other => {
            if let Some(msg) = other.message(&data_dir) {
                eprintln!("{msg}");
            }
            return Ok(1);
        }
    }
    run_start(&parsed)
}

// ── list / paths (the channel queries) ──────────────────────────────────

/// `pi-rust list` — the server's session list (A4).
pub fn list(args: &[String]) -> Result<i32> {
    let Some(parsed) = parse_query_args(args)? else {
        println!("{LIST_HELP}");
        return Ok(0);
    };
    let data_dir = resolve_data_dir(parsed.data_dir)?;
    ask(&data_dir, "list", parsed.json, format_list_human)
}

/// `pi-rust paths` — the server's resolved paths (A4 — the canonical
/// E7S6 layout: the four file kinds + the config-path components + the
/// store + the socket + the pid-file location).
pub fn paths(args: &[String]) -> Result<i32> {
    let Some(parsed) = parse_query_args(args)? else {
        println!("{PATHS_HELP}");
        return Ok(0);
    };
    let data_dir = resolve_data_dir(parsed.data_dir)?;
    ask(&data_dir, "paths", parsed.json, format_paths_human)
}

/// The query client (the `status` command's shape): ask `command`,
/// print the answer (human via `human`, or `--json` passthrough). Exit
/// 1 when no server runs (nobody / silent) or the answer failed.
fn ask(data_dir: &Path, command: &str, json_out: bool, human: fn(&Value) -> String) -> Result<i32> {
    let path = socket_path(data_dir);
    match exchange(&path, &Request::new(command, json!({})), ASK_TIMEOUT)? {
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
                    "pi-rust: the server answered {command} with an error: {}",
                    response.error.as_deref().unwrap_or("(no message)")
                );
                return Ok(1);
            }
            let payload = response.data.unwrap_or(Value::Null);
            if json_out {
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                print!("{}", human(&payload));
            }
            Ok(0)
        }
    }
}

/// The human `list` print (D-5 — the `--list-sessions` field set as a
/// table): a count header + aligned rows (id, name, cwd, updated,
/// entries — the `file` path stays in the `--json` passthrough; a
/// table row with full paths would bury the listing). An empty store
/// reads `no sessions` (the server answered — exit 0); a payload that
/// is not the contract's array renders `-` (the mismatch stays
/// visible — the `format_status_human` rule).
fn format_list_human(payload: &Value) -> String {
    let Some(sessions) = payload.as_array() else {
        return "-\n".to_string();
    };
    if sessions.is_empty() {
        return "no sessions\n".to_string();
    }
    let text = |v: &Value, key: &str| match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        _ => "-".to_string(),
    };
    let rows: Vec<[String; 5]> = sessions
        .iter()
        .map(|s| {
            [
                text(s, "id"),
                text(s, "name"),
                text(s, "cwd"),
                text(s, "updated"),
                s.get("entries")
                    .and_then(Value::as_u64)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();
    // The column widths (the first four columns pad; the trailing
    // "entries" row is self-describing).
    let mut widths = [0usize; 4];
    for row in &rows {
        for (i, cell) in row.iter().enumerate().take(4) {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let mut out = format!("{} sessions\n", rows.len());
    for row in &rows {
        out.push_str(&format!(
            "  {:width1$}  {:width2$}  {:width3$}  {:width4$}  {} entries\n",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            width1 = widths[0],
            width2 = widths[1],
            width3 = widths[2],
            width4 = widths[3],
        ));
    }
    out
}

/// The human `paths` print (D-5 — aligned rows like
/// `format_status_human`; no state preamble — `paths` has none). A
/// missing/unreadable field renders `-` (the payload is this server's
/// own contract — a mismatch is visible, not hidden).
fn format_paths_human(payload: &Value) -> String {
    let text = |key: &str| match payload.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(v @ (Value::Number(_) | Value::Bool(_))) => v.to_string(),
        _ => "-".to_string(),
    };
    let row = |name: &str, value: String| format!("  {name:<14}{value}\n");
    let mut out = String::new();
    out.push_str(&row("data dir", text("data_dir")));
    out.push_str(&row("agent dir", text("agent_dir")));
    // The E7S6 layout kinds (state/cache — mapped + reported, not
    // created; the `status` human format carries the same rows).
    out.push_str(&row("state", text("state_dir")));
    out.push_str(&row("cache", text("cache_dir")));
    out.push_str(&row("settings", text("settings_path")));
    out.push_str(&row("mcp", text("mcp_path")));
    out.push_str(&row("auth", text("auth_path")));
    out.push_str(&row("store", text("store_path")));
    // The extra roots only when a custom session dir extends the store
    // (the `format_status_human` rule).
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
    out.push_str(&row("socket", text("socket")));
    out.push_str(&row("pid file", text("pid_file")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    // The contract's path helper (the E7S3 module's — the tests pin the
    // name + location; the command code reads the pid through
    // `read_supervisor_pid`).
    use crate::server_supervisor::supervisor_pid_path;

    #[test]
    fn the_argument_parsing_covers_the_surface() {
        // start/restart: the three dir flags + --help + the typed
        // rejections (the server_cli shape, D-6).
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
        let parsed = parse_dirs_args(&args, "start").unwrap().unwrap();
        assert_eq!(parsed.data_dir, Some(PathBuf::from("/d")));
        assert_eq!(parsed.agent_dir, Some(PathBuf::from("/a")));
        assert_eq!(parsed.session_dir.as_deref(), Some("/s"));
        assert!(parse_dirs_args(&["--help".to_string()], "start")
            .unwrap()
            .is_none());
        assert!(parse_dirs_args(&["--nope".to_string()], "start").is_err());
        assert!(parse_dirs_args(&["--data-dir".to_string()], "restart").is_err()); // missing value
                                                                                   // stop: --data-dir only (+ --help + the typed rejection).
        let parsed = parse_stop_args(&["--data-dir".to_string(), "/d".to_string()])
            .unwrap()
            .unwrap();
        assert_eq!(parsed.data_dir, Some(PathBuf::from("/d")));
        assert!(parse_stop_args(&["--help".to_string()]).unwrap().is_none());
        assert!(parse_stop_args(&["--json".to_string()]).is_err());
        // list/paths: --data-dir + --json (+ --help + the rejection).
        let parsed = parse_query_args(&[
            "--data-dir".to_string(),
            "/d".to_string(),
            "--json".to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(parsed.data_dir, Some(PathBuf::from("/d")));
        assert!(parsed.json);
        assert!(parse_query_args(&["--help".to_string()]).unwrap().is_none());
        assert!(parse_query_args(&["--agent-dir".to_string(), "/a".to_string()]).is_err());
    }

    #[test]
    fn the_supervise_child_command_carries_the_dirs() {
        let parsed = ControlDirs {
            data_dir: Some(PathBuf::from("/flag")),
            agent_dir: Some(PathBuf::from("/a")),
            session_dir: Some("/s".to_string()),
        };
        // The data dir is ALWAYS explicit (the resolved one — the flag
        // value is replaced by the resolved dir the caller passes).
        assert_eq!(
            supervise_args(&parsed, Path::new("/resolved")),
            vec![
                "supervise",
                "--data-dir",
                "/resolved",
                "--agent-dir",
                "/a",
                "--session-dir",
                "/s"
            ]
        );
        assert_eq!(
            supervise_args(&ControlDirs::default(), Path::new("/resolved")),
            vec!["supervise", "--data-dir", "/resolved"]
        );
    }

    #[test]
    fn the_list_human_format_is_a_table_over_the_contract_fields() {
        // Empty store: the server answered — the honest "no sessions".
        assert_eq!(format_list_human(&json!([])), "no sessions\n");
        // A payload that is not the contract's array: `-` (visible).
        assert_eq!(format_list_human(&json!({"oops": 1})), "-\n");
        let payload = json!([
            {
                "file": "/a/sessions/one.jsonl",
                "id": "one",
                "cwd": "/tmp",
                "name": "First session",
                "parentSession": null,
                "updated": "2026-12-17T00:00:00Z",
                "entries": 3
            },
            {
                "file": "/a/sessions/two.jsonl",
                "id": "two",
                "cwd": "/work",
                "name": null,
                "parentSession": "one",
                "updated": null,
                "entries": 0
            }
        ]);
        let out = format_list_human(&payload);
        assert!(out.starts_with("2 sessions\n"), "the count header: {out}");
        for expect in [
            "one",
            "First session",
            "/tmp",
            "2026-12-17T00:00:00Z",
            "3 entries",
            "two",
            "/work",
            "0 entries",
        ] {
            assert!(out.contains(expect), "the row lacks {expect}: {out}");
        }
        // The null name/updated render `-` (the format_status_human rule).
        assert!(out.contains("  -  "), "the null cell renders -: {out}");
        // The file path stays OUT of the table (the --json passthrough
        // carries it — a full path would bury the rows).
        assert!(
            !out.contains("one.jsonl"),
            "the table omits the file: {out}"
        );
    }

    #[test]
    fn the_paths_human_format_is_aligned_rows() {
        let payload = json!({
            "data_dir": "/data/dir",
            "agent_dir": "/agent/dir",
            "state_dir": "/state/dir",
            "cache_dir": "/cache/dir",
            "settings_path": "/agent/dir/settings.json",
            "mcp_path": "/agent/dir/mcp.json",
            "auth_path": "/agent/dir/auth.json",
            "store_path": "/agent/dir/sessions",
            "store_roots": ["/agent/dir/sessions"],
            "socket": "/data/dir/server.sock",
            "pid_file": "/data/dir/supervisor.pid"
        });
        let out = format_paths_human(&payload);
        for label in [
            "data dir",
            "agent dir",
            "state",
            "cache",
            "settings",
            "mcp",
            "auth",
            "store",
            "socket",
            "pid file",
        ] {
            assert!(out.contains(label), "the row lacks {label}: {out}");
        }
        assert!(out.contains("/data/dir/server.sock"), "the socket: {out}");
        assert!(
            out.contains("/data/dir/supervisor.pid"),
            "the pid file: {out}"
        );
        // The extra-roots row only with more than one root.
        assert!(!out.contains("store roots"), "single root: {out}");
        let mut two = payload.clone();
        two["store_roots"] = json!(["/a", "/b"]);
        assert!(format_paths_human(&two).contains("store roots"));
        // A missing field renders `-` (visible, not hidden).
        assert!(format_paths_human(&json!({})).contains('-'));
    }

    #[test]
    fn the_stop_outcome_messages_name_the_case() {
        let dir = Path::new("/data/dir");
        assert!(StopOutcome::Stopped.message(dir).is_none());
        let not_running = StopOutcome::NotRunning.message(dir).unwrap();
        assert!(not_running.contains("server not running"), "{not_running}");
        assert!(not_running.contains("server.sock"), "{not_running}");
        let unsupervised = StopOutcome::Unsupervised.message(dir).unwrap();
        assert!(
            unsupervised.contains("not started under supervision"),
            "{unsupervised}"
        );
        let failed = StopOutcome::Failed("the stop did not take".to_string())
            .message(dir)
            .unwrap();
        assert!(failed.starts_with("pi-rust: "), "{failed}");
    }

    #[test]
    fn the_pid_file_path_is_the_contract_name() {
        // The E7S3 contract's name + location (the private data dir).
        assert_eq!(
            supervisor_pid_path(Path::new("/data/dir")),
            Path::new("/data/dir/supervisor.pid")
        );
    }
}
