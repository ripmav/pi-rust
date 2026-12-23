use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::agent::{Core, EventLog, Item, QueuedUser};
use crate::client::{BridgeClient, Decision, INIT_TIMEOUT_MS};
use crate::model::FakeDriver;
use crate::provider::{build_provider_keyed, ProviderDriver};
use crate::session::Session;
use crate::transport;

#[derive(Debug)]
struct RunSpec {
    text: String,
    steps: Vec<Value>,
    /// (mime, base64) attachments for `--image` (first prompt run only).
    images: Vec<(String, String)>,
    /// WP-704: the fake driver's compaction summary (scenario `compact_summary`).
    compact_summary: String,
}

/// MIME detection by magic bytes (png/jpeg/gif/webp — the formats the
/// upstream `@file` image path accepts).
fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() > 7 && bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.len() > 2 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() > 3 && &bytes[..4] == b"GIF8" {
        Some("image/gif")
    } else if bytes.len() > 11 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(T[(b0 >> 2) as usize] as char);
        out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[(((b1 & 15) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(b2 & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Read + validate an `--image` attachment: typed errors for missing files
/// and unsupported formats (S8).
fn read_image_attachment(path: &Path) -> Result<(String, String)> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("--image: cannot read file: {}", path.display()))?;
    let mime = match detect_image_mime(&bytes) {
        Some(m) => m,
        None => bail!(
            "--image: not a supported image format (png, jpeg, gif, webp): {}",
            path.display()
        ),
    };
    Ok((mime.to_string(), b64(&bytes)))
}

/// Scenario JSON: `user_messages: [string]` plus per-message `model_scripts`
/// (index-aligned; omitted = empty script). Steps:
/// `{"text":"..."}` | `{"tool_call":{"name":"...","input":{...}}}`.
/// WP-704: optional top-level `compact: {window, reserve, keep}` (JSON
/// numbers; the fake model has no catalog contextWindow, so the override
/// drives the auto trigger) and `compact_summary` (the fake's summary text).
/// Returns (runs, the compact override).
/// Scenario compaction-trigger override (WP-405).
type CompactOverride = Option<(u64, u64, u64)>;

fn parse_scenario(v: &Value) -> Result<(Vec<RunSpec>, CompactOverride)> {
    let user_messages = v
        .get("user_messages")
        .and_then(Value::as_array)
        .context("scenario needs `user_messages: [string]`")?;
    let scripts = v
        .get("model_scripts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let compact = match v.get("compact") {
        None => None,
        Some(c) => {
            let field = |k: &str| -> Result<u64> {
                c.get(k)
                    .and_then(Value::as_u64)
                    .with_context(|| format!("scenario compact.{k} must be a JSON number"))
            };
            Some((field("window")?, field("reserve")?, field("keep")?))
        }
    };
    let compact_summary = v
        .get("compact_summary")
        .and_then(Value::as_str)
        .unwrap_or(crate::model::DEFAULT_COMPACT_SUMMARY)
        .to_string();
    let mut runs = Vec::new();
    for (i, m) in user_messages.iter().enumerate() {
        let text = m
            .as_str()
            .with_context(|| format!("user_messages[{i}] must be a string"))?
            .to_string();
        let steps = scripts
            .get(i)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        runs.push(RunSpec {
            text,
            steps,
            images: Vec::new(),
            compact_summary: compact_summary.clone(),
        });
    }
    if runs.is_empty() {
        bail!("scenario needs at least one user message");
    }
    Ok((runs, compact))
}

pub(crate) fn find_sidecar(cwd: &Path) -> Result<PathBuf> {
    if let Ok(p) = std::env::var("PI_RUST_SIDECAR") {
        return Ok(PathBuf::from(p));
    }
    // Walk up from cwd, then from the executable's directory (a deployed
    // binary finds its own sidecar regardless of cwd).
    let mut roots = vec![cwd.to_path_buf()];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            roots.push(d.to_path_buf());
        }
    }
    for root in roots {
        let mut dir = root;
        for _ in 0..6 {
            let cand = dir.join("sidecar").join("index.mjs");
            if cand.is_file() {
                return Ok(cand);
            }
            if !dir.pop() {
                break;
            }
        }
    }
    bail!(
        "sidecar/index.mjs not found from {} (set PI_RUST_SIDECAR)",
        cwd.display()
    )
}

/// Non-interactive scenario runner (no REPL in v0).
pub const USAGE: &str = "usage: pi-rust [options] [--] [@files...] [messages...]

  --extension-dir <path>    extension directory (repeatable; after the project .pi/extensions and the agent dir)
  --agent-dir <path>        agent directory (default: $PI_CODING_AGENT_DIR or ~/.pi/agent)
  --isolated                use a fresh temporary agent dir (hermetic)
  --scenario <path>         scenario JSON (one of --scenario/--prompt/--template)
  --prompt <text>           one prompt (one of --scenario/--prompt/--template)
  --template <name> [args]  expand a prompt template into the prompt (one of the three; args map to $1..$9)
  --image <path>            attach an image to the prompt (repeatable; png/jpeg/gif/webp; needs --prompt/--template/a message)
  --provider <id>           model provider (default: settings or fake)
  --model <id>              model id (default: settings defaultModel)
  --api-key <key>           API key for this run only (never written to auth.json; needs a model)
  --thinking <level>        thinking level: off, minimal, low, medium, high, xhigh, max
  --models <patterns>       comma-separated startup model scope (exact ids, case-insensitive * globs, optional :<thinking>)
  --list-models [search]    list available models (optional fuzzy search), then exit
  --command <name> [args]   run an extension command after ready (repeatable)
  --session-file <path>     explicit session file location
  -c, --continue            continue the most recent session for the cwd
  --session <path|id>       open a session by file path or full/partial id
  --session-id <id>         use the session with this id for the cwd, creating it otherwise
  --session-dir <dir>       session storage/lookup dir (beats the sessionDir setting)
  --no-session              run without writing a session file
  -n, --name <name>         set the session name at start
  --resume <file|id>        resume an existing session
  --fork <file|id>          fork a new session from an existing one
  --list-sessions           print the session listing as NDJSON, then exit
  --print-usage             emit a cumulative usage event before the transcript
  -p, --print               print mode: stdout = final assistant text only (same as --mode text)
  --mode <m>                text|json|rpc — text = --print; json = upstream-shaped event stream; rpc = the upstream NDJSON command protocol on stdin/stdout, the full 33-command surface (no --prompt/--scenario) — see docs/rpc.md
  --bench                   measure the perf baseline (cold start, idle RSS, bridge throughput), then exit
  --approve, -a             Trust project-local files for this run
  --no-approve, -na         Ignore project-local files for this run
  --tools, -t <list>        tool selection: an allowlist (read,bash,*, mcp__x) or, all-entries, +name/-name modifiers on the default (see --exclude-tools)
  --exclude-tools, -xt <list>  remove tools by name or * pattern (applies to built-ins, MCP, extension tools)
  --no-builtin-tools, -nbt  start with all built-in tools disabled (MCP/extension tools kept)
  --no-tools, -nt           start with all tools disabled (built-ins, extension, MCP)
  --system-prompt <text>    replace the system prompt (text or an existing file path)
  --append-system-prompt <text>  append text or a file to the system prompt (repeatable)
  -e, --extension <path>    load an extension file or directory (repeatable; joins --extension-dir)
  -ne, --no-extensions      skip discovered/configured extensions (explicit -e paths still load)
  --no-mcp                  disable built-in MCP support (no servers connect, no MCP tools)
  --skill <path>            load a skill file or directory (repeatable)
  -ns, --no-skills          skip discovered/configured skills (explicit --skill paths still load)
  --prompt-template <path>  load a prompt template file or directory (repeatable)
  -np, --no-prompt-templates  skip discovered/configured templates (explicit paths still load)
  --theme <path>            load a theme file or directory (repeatable)
  --use-theme <name[/name]> select the initial interactive theme for this run
  --no-themes               skip discovered/configured themes (explicit --theme paths still load)
  -nc, --no-context-files   skip AGENTS.md/CLAUDE.md discovery
  --verbose                 verbose startup info on the core log
  --offline                 no startup network activity (pi-rust is already network-free: the catalog is the bundled snapshot; sets PI_OFFLINE for children)
  --tui-mode <mode>         regular|fullscreen (v0: fullscreen only — regular warns)
  --export <input> [output] export a session file to HTML and exit (output = the first positional message or a derived name)
  --version                 print the version and exit
  -h, --help                show this help and exit

positional input: messages and @files (a message may follow -- so it can begin with -); non-TTY stdin is prepended. With a non-TTY stdin or stdout and no explicit mode, print mode is selected (upstream cli-integration.md).

subcommands:
  auth login <provider>     log in to a provider (account or --api-key); --no-browser prints URLs
  auth logout <provider>    remove the stored credentials for a provider
  auth check [--provider|--model] [--json] [--credentials] [--no-refresh]
                            print ready/not_ready/invalid (exit 0/1/2)
  auth print-api-key [--provider|--model]
                            print the resolved API key
  auth print-bearer-token [--provider|--model] [--min-expiry <duration>]
                            print a resolved OAuth bearer token (v0: no refresh)
  ext new <name>            scaffold a new Rust extension into <name>/ (--dir, --pi-ext; see docs/ext-authoring.md)
  mcp add <name> [--] <command...>
                            add an MCP server to the agent-dir mcp.json (--url <url> for HTTP;
                            --env/--cwd/--exposure/--description; pi mcp --help for all)
  mcp remove <name>         remove an MCP server from mcp.json
  mcp list                  show configured MCP servers + live state (exit 1 on failure)
  mcp login <name>          typed rejection: OAuth sign-in ships with E3S6 (D17 backlog)
  mcp logout <name>         typed rejection: OAuth sign-out ships with E3S6 (D17 backlog)
  serve [--data-dir <dir>] [--agent-dir <dir>] [--session-dir <dir>]
                            run the server daemon in the foreground (E7S2): takes the socket lock,
                            holds the session store + agent dir, answers ping/status (D27-D29)
  status [--data-dir <dir>] [--json]
                            ask the running server for its status (exit 1 when none runs)
  supervise [--data-dir <dir>] [--agent-dir <dir>] [--session-dir <dir>]
                            run the server under the E7S3 supervisor: detaches, leads a process
                            group, restarts the serve child after a crash (backoff 1/2/4/8/16 s),
                            refuses a start that will not come up; stop it with SIGINT/SIGTERM
  start [--data-dir <dir>] [--agent-dir <dir>] [--session-dir <dir>]
                            start the server under the supervisor (E7S5): refuses when a server is
                            already managed (pid file live or the channel answers), spawns
                            `supervise`, waits until the server serves (exit 0)
  stop [--data-dir <dir>]
                            stop the supervised server (E7S5): SIGTERM to the supervisor (POSIX) or
                            a stop-request file it polls (Windows); waits for exit + lock release
  restart [--data-dir <dir>] [--agent-dir <dir>] [--session-dir <dir>]
                            stop (if running) then start (E7S5) — from cold: plain start
  list [--data-dir <dir>] [--json]
                            ask the running server for its session list (E7S5; exit 1 when none runs)
  paths [--data-dir <dir>] [--json]
                            ask the running server for its resolved paths (E7S5; exit 1 when none runs)

env: PI_CODING_AGENT_DIR (agent dir, upstream name), PI_CODING_AGENT_SESSION_DIR (session dir, upstream name), PI_OFFLINE (offline mode marker), PI_RUST_SIDECAR (sidecar entry), PI_RUST_NODE (node binary).
exit codes: 0 clean · 1 fatal (startup/config) · 2 model-script or shutdown failure · 3 degraded (sidecar crashed mid-run; built-ins kept working)
";

/// The permissive extension-flag step of the main parse loop (upstream
/// `unknownFlags` parity): `--name=value` and `--name value` collect
/// (a bare `--name` is boolean `true`), last occurrence wins. `--` is
/// handled by the main parse loop itself (positional collection), so a
/// `--` reaching this step is a bug (defensive bail).
fn ext_flag_step(
    args: &[String],
    i: &mut usize,
    ext_flags: &mut std::collections::BTreeMap<String, Value>,
) -> Result<bool> {
    let arg = &args[*i];
    if arg == "--" {
        bail!("`--` must be handled by the main parse loop (positional collection)");
    }
    let rest = &arg[2..];
    match rest.split_once('=') {
        Some((name, v)) => {
            ext_flags.insert(name.to_string(), json!(v));
        }
        None => {
            if *i + 1 < args.len() && !args[*i + 1].starts_with('-') {
                ext_flags.insert(rest.to_string(), json!(args[*i + 1].clone()));
                *i += 1;
            } else {
                ext_flags.insert(rest.to_string(), json!(true));
            }
        }
    }
    Ok(false)
}

/// Upstream `isTruthyEnvFlag` (1/true/yes, case-insensitive) — the
/// PI_OFFLINE truthiness.
fn is_truthy_env(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

pub async fn run() -> Result<i32> {
    // WP-905: cold-start anchor (arg parsing is negligible; sidecar spawn,
    // node startup and init dominate).
    let t0 = std::time::Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // E5S12 slice B (`--offline`, upstream main.ts): pi-rust startup is
    // ALREADY network-free — the model catalog is the bundled snapshot
    // (D14; there is no catalog refresh to disable). The flag (or the
    // PI_OFFLINE env) sets the upstream env markers for child processes
    // and is accepted for parity; `--list-models` lists the local
    // snapshot either way.
    if args.iter().any(|a| a == "--offline")
        || std::env::var("PI_OFFLINE")
            .ok()
            .is_some_and(|v| is_truthy_env(&v))
    {
        std::env::set_var("PI_OFFLINE", "1");
        std::env::set_var("PI_SKIP_VERSION_CHECK", "1");
    }
    // WP-1007: subcommand before option parsing — `pi-rust auth login <provider>`.
    if args.first().map(String::as_str) == Some("auth") {
        let cwd = std::env::current_dir().context("cwd")?;
        return Ok(crate::auth_login::run(&args[1..], &cwd, &|c| {
            find_sidecar(c).map_err(|e| e.to_string())
        })
        .await);
    }
    // WP-1217: `pi-rust ext new <name>` — scaffold a new user extension
    // (a standalone bridge-v6-speaking crate + pi-ext.toml + harness).
    if args.first().map(String::as_str) == Some("ext") {
        return crate::ext_new::run(&args[1..]);
    }
    // E5S9: `pi mcp add/remove/list[/login/logout]` — manage the agent-dir
    // mcp.json without a session (upstream extensions/mcp/cli.ts; OAuth
    // login/logout are typed rejections naming the E3S6 backlog).
    if args.first().map(String::as_str) == Some("mcp") {
        let cwd = std::env::current_dir().context("cwd")?;
        return crate::mcp_cli::run(&args[1..], &cwd, None).await;
    }
    // E7S2: `pi-rust serve` — the server daemon (foreground per D29; the
    // socket lock + the lean hold + ping/status per D27/D28) and
    // `pi-rust status` — its client. The control CLI that wraps them
    // (start/stop/restart/list/paths) landed with E7S5 (the dispatch
    // below); D27–D29 stay open for confirmation.
    if args.first().map(String::as_str) == Some("serve") {
        return crate::server_cli::serve(&args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("status") {
        return crate::server_cli::status(&args[1..]);
    }
    // E7S4: `pi-rust __worker` — the HIDDEN worker mode (D31, open:
    // assumed (a)): the same binary spawned as one session's worker
    // process (D26a crash boundary). Internal — NOT in --help (the
    // worker mode is not user-facing; the control CLI is E7S5, below).
    if args.first().map(String::as_str) == Some("__worker") {
        return crate::worker::worker_main(&args[1..]).await;
    }
    // E7S3: `pi-rust supervise` — the detached supervisor (D30 entry):
    // it WRAPS the E7S2 `serve` daemon (the child holds the store +
    // the channel), leads its process group, restarts it after a crash
    // (1/2/4/8/16 s backoff), refuses a start that will not come up.
    // The control CLI (start/stop/restart/list/paths) wraps THIS since
    // E7S5 (the dispatch below).
    if args.first().map(String::as_str) == Some("supervise") {
        return crate::server_supervisor::supervise(&args[1..]).await;
    }
    // E7S5: `pi-rust start|stop|restart|list|paths` — the control CLI
    // (D-2: process control around the supervisor + channel queries;
    // the pid file <data-dir>/supervisor.pid is the stop handle — the
    // stop-request file is the Windows cross-process stop).
    if args.first().map(String::as_str) == Some("start") {
        return crate::server_control::start(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("stop") {
        return crate::server_control::stop(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("restart") {
        return crate::server_control::restart(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("list") {
        return crate::server_control::list(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("paths") {
        return crate::server_control::paths(&args[1..]);
    }
    let mut ext_dirs: Vec<String> = Vec::new();
    let mut agent_dir: Option<PathBuf> = None;
    let mut isolated = false;
    let mut scenario_path: Option<PathBuf> = None;
    let mut session_file: Option<PathBuf> = None;
    let mut list_sessions = false;
    let mut print_usage = false;
    let mut resume_ref: Option<String> = None;
    let mut fork_ref: Option<String> = None;
    let mut commands: Vec<(String, Vec<String>)> = Vec::new();
    let mut provider_flag: Option<String> = None;
    let mut model_id: Option<String> = None;
    let mut trust_override: Option<bool> = None;
    let mut prompt: Option<String> = None;
    let mut bench = false;
    // E5S4 part 2: tool selection (upstream cli/args.ts flag names).
    let mut tools_flag: Option<String> = None;
    let mut exclude_tools_flag: Option<String> = None;
    let mut no_builtin_tools = false;
    let mut no_tools = false;
    let mut image_paths: Vec<PathBuf> = Vec::new();
    let mut out_mode: Option<crate::agent::OutputMode> = None;
    let mut template_name: Option<String> = None;
    let mut template_args: Vec<String> = Vec::new();
    // E5S12 slice A: the one-shot + session + model surface (upstream
    // cli.md flag names; see docs/cli-reference.md).
    let mut continue_flag = false;
    let mut session_ref: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut session_dir_flag: Option<String> = None;
    let mut no_session = false;
    let mut name_flag: Option<String> = None;
    let mut api_key_flag: Option<String> = None;
    let mut thinking_flag: Option<String> = None;
    let mut models_flag: Option<Vec<String>> = None;
    // `--list-models [search]`: outer = flag present, inner = search pattern.
    let mut list_models: Option<Option<String>> = None;
    // E5S12 slice B: the resource/tool flags, verbosity and --export
    // (upstream cli.md/args.ts names; see docs/cli-reference.md).
    let mut system_prompt_flag: Option<String> = None;
    let mut append_system_prompt: Vec<String> = Vec::new();
    let mut extensions_flag: Vec<String> = Vec::new();
    let mut no_extensions = false;
    let mut no_mcp = false;
    let mut skills_flag: Vec<String> = Vec::new();
    let mut no_skills = false;
    let mut prompt_templates_flag: Vec<String> = Vec::new();
    let mut no_prompt_templates = false;
    let mut themes_flag: Vec<String> = Vec::new();
    let mut use_theme_flag: Option<String> = None;
    let mut no_themes = false;
    let mut no_context_files = false;
    let mut verbose = false;
    let mut tui_mode_flag: Option<String> = None;
    let mut export_ref: Option<String> = None;
    // Positional input (upstream parseArgs): `[message...]` + `@file...`
    // (a message may follow `--`, so a prompt can begin with `-`).
    let mut messages: Vec<String> = Vec::new();
    let mut file_args: Vec<String> = Vec::new();
    // WP-1216: the CLI extension flags (upstream `unknownFlags` —
    // permissive: any `--name[=value]` the core doesn't know is
    // collected for the core extensions' `getFlag`; last occurrence
    // wins, the value is the next arg when it isn't a flag, a bare
    // `--name` is boolean `true`; the scan stops at `--` (upstream
    // parseArgs — everything after is positional; pi-rust has no
    // positional input, so a remainder is an error)).
    let mut ext_flags: std::collections::BTreeMap<String, Value> =
        std::collections::BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let val = |args: &Vec<String>, i: &mut usize| -> Result<String> {
            *i += 1;
            args.get(*i).cloned().context("missing value for argument")
        };
        match args[i].as_str() {
            "--help" | "-h" => {
                print!("{USAGE}"); // USAGE already ends with a newline
                return Ok(0);
            }
            // v0.1.0 (WP-1002): the installed release identifies itself.
            "--version" => {
                println!("pi-rust {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            "--extension-dir" => ext_dirs.push(val(&args, &mut i)?),
            "--agent-dir" => agent_dir = Some(PathBuf::from(val(&args, &mut i)?)),
            "--isolated" => isolated = true,
            "--scenario" => scenario_path = Some(PathBuf::from(val(&args, &mut i)?)),
            "--session-file" => session_file = Some(PathBuf::from(val(&args, &mut i)?)),
            "--list-sessions" => list_sessions = true,
            "--print-usage" => print_usage = true,
            "--resume" => resume_ref = Some(val(&args, &mut i)?),
            "--fork" => fork_ref = Some(val(&args, &mut i)?),
            "-c" | "--continue" => continue_flag = true,
            "--session" => session_ref = Some(val(&args, &mut i)?),
            "--session-id" => session_id = Some(val(&args, &mut i)?),
            "--session-dir" => session_dir_flag = Some(val(&args, &mut i)?),
            "--no-session" => no_session = true,
            "-n" | "--name" => name_flag = Some(val(&args, &mut i)?),
            "--api-key" => api_key_flag = Some(val(&args, &mut i)?),
            "--thinking" => thinking_flag = Some(val(&args, &mut i)?),
            "--models" => {
                let v = val(&args, &mut i)?;
                models_flag = Some(
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                );
            }
            "--list-models" => {
                // Upstream: the next arg is a search pattern when it is
                // neither a flag nor a file arg.
                if i + 1 < args.len()
                    && !args[i + 1].starts_with('-')
                    && !args[i + 1].starts_with('@')
                {
                    list_models = Some(Some(args[i + 1].clone()));
                    i += 1;
                } else {
                    list_models = Some(None);
                }
            }
            "--provider" => provider_flag = Some(val(&args, &mut i)?),
            "--model" => model_id = Some(val(&args, &mut i)?),
            // E5S12 slice B: the resource/tool flags (upstream args.ts
            // names/aliases — exact parity).
            "--system-prompt" => system_prompt_flag = Some(val(&args, &mut i)?),
            "--append-system-prompt" => append_system_prompt.push(val(&args, &mut i)?),
            "-e" | "--extension" => {
                let v = val(&args, &mut i)?;
                if let Some(b) = v.strip_prefix("builtin:") {
                    bail!("--extension: builtin:{b} is not supported in v0 — the built-in extensions load automatically (--no-mcp disables the built-in MCP support)");
                }
                extensions_flag.push(v);
            }
            "-ne" | "--no-extensions" => no_extensions = true,
            "--no-mcp" => no_mcp = true,
            "--skill" => skills_flag.push(val(&args, &mut i)?),
            "-ns" | "--no-skills" => no_skills = true,
            "--prompt-template" => prompt_templates_flag.push(val(&args, &mut i)?),
            "-np" | "--no-prompt-templates" => no_prompt_templates = true,
            "--theme" => themes_flag.push(val(&args, &mut i)?),
            "--use-theme" => {
                let v = val(&args, &mut i)?;
                // Upstream: a flag-shaped value is an error, not the theme.
                if v.starts_with('-') {
                    bail!("--use-theme requires a theme name");
                }
                use_theme_flag = Some(v);
            }
            "--no-themes" => no_themes = true,
            "-nc" | "--no-context-files" => no_context_files = true,
            "--verbose" => verbose = true,
            "--offline" => {} // consumed here; the env markers are set at the top of run()
            "--tui-mode" => {
                let v = val(&args, &mut i)?;
                match v.as_str() {
                    "regular" | "fullscreen" => tui_mode_flag = Some(v),
                    other => bail!("invalid --tui-mode '{other}' (valid: regular, fullscreen)"),
                }
            }
            "--export" => export_ref = Some(val(&args, &mut i)?),
            "--prompt" => prompt = Some(val(&args, &mut i)?),
            // WP-905: perf baseline run (no prompt/scenario; exits after
            // measuring cold start, idle RSS and bridge throughput).
            "--bench" => bench = true,
            // WP-1102 (D5): project trust override (upstream flag names;
            // last occurrence wins, as upstream).
            "--approve" | "-a" => trust_override = Some(true),
            "--no-approve" | "-na" => trust_override = Some(false),
            // E5S4 part 2: tool selection (upstream flag names).
            "--tools" | "-t" => tools_flag = Some(val(&args, &mut i)?),
            "--exclude-tools" | "-xt" => exclude_tools_flag = Some(val(&args, &mut i)?),
            "--no-builtin-tools" | "-nbt" => no_builtin_tools = true,
            "--no-tools" | "-nt" => no_tools = true,
            // WP-610: one-shot stdout variants (upstream print-mode parity).
            "-p" | "--print" => {
                let m = out_mode.unwrap_or(crate::agent::OutputMode::Text);
                anyhow::ensure!(
                    m == crate::agent::OutputMode::Text,
                    "--mode json conflicts with --print (text)"
                );
                out_mode = Some(crate::agent::OutputMode::Text);
            }
            "--mode" => {
                let v = val(&args, &mut i)?;
                let m = match v.as_str() {
                    "text" => crate::agent::OutputMode::Text,
                    "json" => crate::agent::OutputMode::Json,
                    "rpc" => crate::agent::OutputMode::Rpc,
                    other => bail!("invalid --mode '{other}' (valid: text, json, rpc)"),
                };
                anyhow::ensure!(
                    out_mode.map(|o| o == m).unwrap_or(true),
                    "--mode conflicts with --print (text)"
                );
                out_mode = Some(m);
            }
            "--image" => image_paths.push(PathBuf::from(val(&args, &mut i)?)),
            "--template" => {
                template_name = Some(val(&args, &mut i)?);
                // Template args: positional tokens until the next flag.
                while i + 1 < args.len() && !args[i + 1].starts_with("--") {
                    i += 1;
                    template_args.push(args[i].clone());
                }
            }
            "--command" => {
                let name = val(&args, &mut i)?;
                // Variadic args: consume until the next `--` flag (or end).
                let mut cargs: Vec<String> = Vec::new();
                while i + 1 < args.len() && !args[i + 1].starts_with("--") {
                    i += 1;
                    cargs.push(args[i].clone());
                }
                commands.push((name, cargs));
            }
            "--" => {
                // Upstream parseArgs: `--` ends the flag scan — everything
                // after is positional (messages, or @files; a prompt may
                // begin with `-`).
                for rest in &args[i + 1..] {
                    if let Some(f) = rest.strip_prefix('@') {
                        file_args.push(f.to_string());
                    } else {
                        messages.push(rest.clone());
                    }
                }
                break;
            }
            other if other.starts_with("--") && other.len() > 2 => {
                // The extension-flag arm (see `ext_flags`).
                ext_flag_step(&args, &mut i, &mut ext_flags)?;
            }
            other if other.starts_with('-') => bail!("unknown argument: {other}\n{USAGE}"),
            other if other.starts_with('@') => {
                // E5S12: `@path` includes a text file or image in the
                // first prompt (upstream file-processor.ts).
                file_args.push(other[1..].to_string());
            }
            other => {
                // E5S12: a positional message (one-shot prompt input).
                messages.push(other.to_string());
            }
        }
        i += 1;
    }
    // E5S12 slice B (`--export <input> [output]`, upstream main.ts): a
    // PRE-run metadata command — export an existing session file to HTML
    // and exit. Upstream runs it right after the version check, BEFORE
    // the flag validations (validateForkFlags & co.), the mode resolution,
    // the session manager and the stdin read — so it lands here, before
    // the conflict block below. The output = the first positional message
    // (upstream `messages[0]`), else the derived default name. HTML-only,
    // like upstream `exportFromFile` (systemPrompt/tools undefined); the
    // session file is loaded through the validating `Session::load`
    // (v1/v2 migrate).
    if let Some(input) = &export_ref {
        let session = Session::load(Path::new(input))
            .with_context(|| format!("--export: loading {input}"))?;
        let out = messages.first().map(PathBuf::from);
        let path = crate::session_io::export_html(&session, out.as_deref(), None)
            .context("--export: writing the HTML export")?;
        println!("Exported to: {}", path.display());
        return Ok(0);
    }

    // E5S12: flag conflicts (upstream cli.md constraints +
    // validateForkFlags/validateSessionIdFlags; pi-rust adds a typed
    // --no-session conflict instead of silently ignoring the resume flags).
    if let Some(id) = &session_id {
        if session_ref.is_some() || continue_flag || resume_ref.is_some() {
            bail!("--session-id cannot be combined with --session, --continue, or --resume");
        }
        valid_session_id(id)?;
    }
    if fork_ref.is_some()
        && (session_ref.is_some() || continue_flag || resume_ref.is_some() || no_session)
    {
        bail!("--fork cannot be combined with --session, --continue, --resume, or --no-session");
    }
    if no_session
        && (session_file.is_some()
            || session_ref.is_some()
            || continue_flag
            || resume_ref.is_some()
            || session_id.is_some())
    {
        bail!("--no-session cannot be combined with --session-file, --session, --continue, --resume, --session-id, or --fork");
    }
    // E5S12 bug round 1: validate --name HERE, before the session block
    // below creates anything — an empty/whitespace name used to bail only
    // after session creation, leaving a stray header-only session file
    // that the next `-c` would resume (most_recent_for_cwd picks by
    // mtime). Flags are validated before any resource is created.
    if name_flag.as_deref().is_some_and(|n| n.trim().is_empty()) {
        bail!("--name requires a non-empty value");
    }
    if session_ref.is_some() && continue_flag {
        // Upstream: --session is resolved before --continue (it wins) —
        // say so instead of silently dropping -c.
        eprintln!("[core] warning: --session takes precedence over --continue");
    }
    if (!messages.is_empty() || !file_args.is_empty())
        && (scenario_path.is_some() || prompt.is_some() || template_name.is_some())
    {
        bail!("positional messages and @file args cannot be combined with --scenario, --prompt, or --template");
    }
    if out_mode == Some(crate::agent::OutputMode::Rpc)
        && (!messages.is_empty() || !file_args.is_empty())
    {
        // Upstream rejects @file in RPC mode; positionals have no delivery
        // channel either (prompts arrive over stdin).
        bail!("rpc mode reads prompts over stdin — @file args and positional messages are not supported");
    }
    if let Some(l) = &thinking_flag {
        // Upstream args.ts: an invalid level is a warning, not an error.
        if !VALID_THINKING_LEVELS.contains(&l.as_str()) {
            eprintln!(
                "[core] warning: invalid thinking level '{l}' (valid: {}) — ignored",
                VALID_THINKING_LEVELS.join(", ")
            );
            thinking_flag = None;
        }
    }

    let cwd = std::env::current_dir().context("cwd")?;

    // E5S12 (upstream readPipedStdin): non-TTY stdin is the prompt source
    // (trimmed; empty = absent). RPC mode never reads it (the command
    // channel owns stdin).
    let stdin_content: Option<String> = if out_mode != Some(crate::agent::OutputMode::Rpc)
        && !std::io::IsTerminal::is_terminal(&std::io::stdin())
    {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("reading piped stdin")?;
        let t = buf.trim();
        (!t.is_empty()).then(|| t.to_string())
    } else {
        None
    };

    // E5S12 (upstream resolveAppMode / cli-integration.md): with no explicit
    // mode, a non-TTY stdin OR stdout selects print mode (-p stays the
    // explicit form); a TTY stays in the TUI (positional messages seed it as
    // initial turns, upstream `initialMessages`).
    let stdin_is_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let stdout_is_tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let one_shot = !messages.is_empty() || !file_args.is_empty() || stdin_content.is_some();
    // pi-rust's own headless inputs run the implicit NDJSON headless
    // contract (event stream, --print-usage, exit codes 2/3 —
    // cli-reference.md) in every stream shape, so auto-selection leaves
    // them alone. Metadata commands list/measure then exit (upstream
    // isPlainRuntimeMetadataCommand; --list-sessions/--bench are pi-rust's
    // equivalents) — they are not prompt runs either.
    let headless_input = prompt.is_some() || scenario_path.is_some() || template_name.is_some();
    let metadata_cmd = list_models.is_some() || list_sessions || bench;
    // Upstream resolveAppMode has NO input condition (completeness fix
    // round 1): a non-TTY run with no explicit mode selects print mode —
    // one-shot input (positional/@file/piped stdin) runs it, and a run
    // with no input at all also lands here, failing with print mode's
    // typed error instead of falling through to the TUI (silent exit 0 +
    // a stray session file — the gap this fixes).
    let auto_print =
        out_mode.is_none() && !headless_input && !metadata_cmd && (!stdin_is_tty || !stdout_is_tty);
    if auto_print {
        out_mode = Some(crate::agent::OutputMode::Text);
    }

    // WP-610 + E5S12: interactive mode — no seeded input and a TTY on
    // stdin/stdout (a non-TTY stdin OR stdout is print mode, above; json/rpc
    // are headless). Computed here because the trust gate (WP-1102) needs it;
    // the TUI block below reuses the value.
    // `--template` counts as a prompt: it expands to one below, before the
    // TUI block is reached.
    let tui_mode = scenario_path.is_none()
        && prompt.is_none()
        && template_name.is_none()
        && !bench
        && !list_sessions
        && matches!(out_mode, None | Some(crate::agent::OutputMode::Text))
        && (!one_shot || (stdin_is_tty && stdout_is_tty));

    if let Some(m) = out_mode {
        use crate::agent::OutputMode::*;
        if m != Rpc {
            anyhow::ensure!(
                prompt.is_some() || scenario_path.is_some() || one_shot,
                "{m:?} mode requires --prompt <text>, --scenario <file>, or a positional message (or piped stdin)"
            );
            anyhow::ensure!(
                !list_sessions,
                "print/json mode cannot be combined with --list-sessions"
            );
        } else {
            anyhow::ensure!(
                prompt.is_none() && scenario_path.is_none(),
                "rpc mode takes prompts over stdin (no --prompt/--scenario)"
            );
        }
    }

    // Agent dir (S6): --agent-dir > PI_CODING_AGENT_DIR > ~/.pi/agent
    // (upstream getAgentDir). --isolated forces a fresh temp dir (the M1
    // hermetic behavior, now opt-in).
    // E5S18 (P0-1): the first-run gate counts only the DEFAULT agent dir —
    // any override (flag, env, --isolated) is hermetic-by-construction and
    // never prompts (upstream `shouldRunFirstTimeSetup` skips on
    // ENV_AGENT_DIR).
    let explicit_agent_dir = agent_dir.is_some()
        || std::env::var("PI_CODING_AGENT_DIR")
            .ok()
            .filter(|v| !v.is_empty())
            .is_some();
    let agent_dir = if isolated {
        std::env::temp_dir().join(format!("pi-rust-agent-{}", uuid::Uuid::new_v4()))
    } else {
        let home = std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        crate::config::resolve_agent_dir(
            agent_dir.as_deref(),
            std::env::var("PI_CODING_AGENT_DIR").ok().as_deref(),
            &home,
        )
    };
    crate::config::ensure_agent_dir(&agent_dir)?;

    // E4S1/WP-1501: provider plugins — the cdylibs in the bundled dir
    // (`<exe dir>/providers/`) + the user dir (`<agentDir>/providers/`,
    // wins on name collision). A failing plugin is a typed log line; the
    // run continues with the remaining providers (E4S1 acceptance).
    let plugins = Arc::new(crate::provider::plugin::PluginSet::load(&agent_dir));

    // M3/WP-301: agent settings from the agent dir (global file only — the
    // project `cwd/.pi/settings.json` merge is WP-1103, gated on the trust
    // model below). Flags beat settings; settings beat the fake-driver
    // default. (Loaded before the trust gate: it reads
    // `defaultProjectTrust`, D4.)
    let agent_config = crate::config::load(&agent_dir).with_context(|| "loading agent config")?;

    // E5S12: the effective session dir — --session-dir flag >
    // PI_CODING_AGENT_SESSION_DIR env > settings `sessionDir` (E5S21)
    // (cli.md precedence, documented in docs/cli-reference.md).
    let session_dir = session_dir_flag
        .clone()
        .or_else(|| {
            std::env::var("PI_CODING_AGENT_SESSION_DIR")
                .ok()
                .filter(|v| !v.is_empty())
        })
        .or_else(|| agent_config.session_dir.clone());

    // E5S12 (`--list-models`, upstream list-models.ts): the available
    // models (bundled catalog + core-native models.json + provider
    // plugins), optionally fuzzy-filtered, then exit — before the trust
    // gate and the runtime (upstream isPlainRuntimeMetadataCommand).
    if let Some(search) = &list_models {
        let mj = match crate::models_json::load(&agent_dir) {
            Ok(m) => m,
            Err(e) => {
                crate::corelog::line(&format!("[core] {e} — continuing with the bundled catalog"));
                crate::models_json::ModelsJson::default()
            }
        };
        print_model_listing(&mj, &plugins, search.as_deref());
        return Ok(0);
    }

    // WP-1102: project trust gate — resolved before every project-gated
    // load (D8: the project skill dir below; WP-1103: the settings/mcp
    // merges). D3: no `project_trust` extension event in v0 (the resolve
    // documents the skipped step).
    let trust_store = crate::trust::ProjectTrustStore::new(&agent_dir);
    let project_trusted = match crate::trust::resolve_project_trusted(
        &cwd,
        &trust_store,
        trust_override,
        agent_config.default_project_trust.as_deref(),
        tui_mode,
    )
    .with_context(|| "resolving project trust")?
    {
        crate::trust::TrustResolution::Resolved(t) => t,
        // D6: the interactive "ask" step — 5 options in upstream
        // order/labels; non-session-only selections persist via the
        // store, session-only apply to this run without writing.
        crate::trust::TrustResolution::Ask => {
            let options = crate::trust::trust_options(&cwd, true);
            match crate::tui::terminal::run_trust_prompt(
                &cwd.display().to_string(),
                &agent_dir,
                &options,
            )
            .with_context(|| "trust prompt")?
            {
                Some(i) => {
                    let opt = &options[i];
                    if !opt.updates.is_empty() {
                        trust_store
                            .set_many(&opt.updates)
                            .with_context(|| "saving trust decision")?;
                    }
                    opt.trusted
                }
                // Upstream: a closed prompt (no selection) = not trusted.
                None => false,
            }
        }
    };

    // WP-801: discover skills (<agentDir>/skills + <cwd>/.pi/skills); invalid
    // skills are skipped with a core-log warning (upstream diagnostics).
    // WP-1102 (D8): the project skill dir is scanned only when trusted.
    // E5S12 slice B: `-ns/--no-skills` skips the discovery; the explicit
    // `--skill` paths always load (upstream: "Explicit --skill paths
    // still load").
    let mut skill_warnings: Vec<String> = Vec::new();
    let mut skills = if no_skills {
        Vec::new()
    } else {
        crate::skills::load(&agent_dir, &cwd, project_trusted, &mut skill_warnings)
    };
    if !skills_flag.is_empty() {
        let mut names: std::collections::HashSet<String> =
            skills.iter().map(|s| s.name.clone()).collect();
        for p in resolve_resource_paths(&cwd, &skills_flag) {
            for s in crate::skills::load_explicit(&p, &mut skill_warnings) {
                if names.insert(s.name.clone()) {
                    skills.push(s);
                }
            }
        }
    }
    for w in &skill_warnings {
        crate::corelog::line(&format!("[core] skill: {w}"));
    }

    // E5S12 slice B (`--theme <path>`, repeatable): the run-scoped extra
    // themes — a file (the name is its stem) or a directory (its *.json
    // files). A missing path is a warning (the skills pattern); the
    // explicit themes resolve ahead of the agent-dir ones for
    // `--use-theme`/the `theme` setting, and they still load under
    // `--no-themes` (upstream).
    let mut extra_themes: std::collections::BTreeMap<String, PathBuf> =
        std::collections::BTreeMap::new();
    for p in resolve_resource_paths(&cwd, &themes_flag) {
        let files: Vec<PathBuf> = if p.is_dir() {
            let entries: Vec<PathBuf> = match std::fs::read_dir(&p) {
                Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
                Err(_) => Vec::new(),
            };
            entries
                .into_iter()
                .filter(|f| f.is_file() && f.extension().is_some_and(|x| x == "json"))
                .collect()
        } else if p.is_file() {
            vec![p.clone()]
        } else {
            crate::corelog::line(&format!(
                "[core] theme: path does not exist: {}",
                p.display()
            ));
            continue;
        };
        for f in files {
            if let Some(name) = f
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
            {
                extra_themes.insert(name, f);
            }
        }
    }
    // E5S12 slice B: the effective prompt-template list — the discovery
    // (skipped under `-np`) plus the explicit `--prompt-template` paths
    // (a file or a directory; the explicit paths always load).
    let template_paths = resolve_resource_paths(&cwd, &prompt_templates_flag);

    // --scenario/--prompt/--template are mutually exclusive (original flags).
    if scenario_path.is_some() && (prompt.is_some() || template_name.is_some())
        || prompt.is_some() && template_name.is_some()
    {
        bail!("--scenario, --prompt and --template are mutually exclusive");
    }
    if !image_paths.is_empty() && scenario_path.is_some() {
        bail!("--image requires --prompt, --template, or a positional message (v0: no scenario attachments)");
    }
    // --template expands to the prompt (S7); discovery reads
    // <agentDir>/prompts + .pi/prompts — E5S12 slice B: plus the
    // explicit --prompt-template paths, minus the discovery under -np.
    if let Some(name) = &template_name {
        let templates = crate::templates::discover_with(
            &agent_dir,
            &cwd,
            project_trusted,
            no_prompt_templates,
            &template_paths,
        );
        let text = crate::templates::apply_list(&templates, name, &template_args.join(" "))?;
        prompt = Some(text);
    }

    let (runs, compact_override) = match (&scenario_path, &prompt) {
        (Some(p), None) => {
            let raw =
                std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?;
            parse_scenario(&serde_json::from_str(&raw).context("scenario must be a JSON object")?)?
        }
        (Some(_), Some(_)) => {
            unreachable!("checked above: scenario + prompt/template are exclusive")
        }
        (None, Some(text)) => (
            vec![RunSpec {
                text: text.clone(),
                steps: vec![],
                images: image_paths
                    .iter()
                    .map(|p| read_image_attachment(p))
                    .collect::<Result<_>>()?,
                compact_summary: crate::model::DEFAULT_COMPACT_SUMMARY.to_string(),
            }],
            None,
        ),
        (None, None) => {
            if one_shot {
                // E5S12: one-shot input (positional messages, @files, piped
                // stdin) — the same runs headless (print mode) and as the
                // TUI's seeded initial turns (upstream initialMessages).
                (
                    build_one_shot_runs(
                        &messages,
                        &file_args,
                        stdin_content.as_deref(),
                        &cwd,
                        &image_paths,
                    )?,
                    None,
                )
            } else if out_mode == Some(crate::agent::OutputMode::Rpc)
                || bench
                || list_sessions
                || tui_mode
            {
                // rpc: prompts arrive over stdin; --bench / --list-sessions /
                // interactive TUI: no seeded runs.
                (Vec::new(), None)
            } else {
                bail!("--scenario <file>, --prompt <text>, --template <name>, a positional message, or piped stdin is required (or --list-sessions)")
            }
        }
    };

    // WP-801: /skill:<name> [args] in a positional prompt expands core-side
    // (upstream _expandSkillCommand runs in all modes); unknown skills pass
    // through unchanged.
    let runs: Vec<RunSpec> = runs
        .into_iter()
        .map(|mut r| {
            if let Some(rest) = r.text.strip_prefix("/skill:") {
                let (name, args) = match rest.find(char::is_whitespace) {
                    Some(i) => (rest[..i].to_string(), rest[i..].trim().to_string()),
                    None => (rest.to_string(), String::new()),
                };
                if let Some(sk) = skills.iter().find(|s| s.name == name) {
                    match crate::skills::expand_skill(sk, &args) {
                        Ok(e) => r.text = e,
                        Err(e) => crate::corelog::line(&format!(
                            "[core] skill expansion failed for {name}: {e}"
                        )),
                    }
                }
            }
            r
        })
        .collect();

    // Isolated agent dir (owned by the core when defaulted) so extension
    // discovery stays deterministic. Upstream semantics: ctx.cwd is the
    // project directory (the child inherits the core's cwd); the agent dir
    // is discovery-only.
    // M3/WP-301: agent settings from the agent dir; the project
    // `cwd/.pi/settings.json` merge (WP-1103) is applied below, gated by
    // the WP-1102 trust resolution above (it reads `defaultProjectTrust`,
    // D4). Flags beat settings; settings beat the fake-driver default.
    if list_sessions {
        list_sessions_json(&agent_dir, session_dir.as_deref())?;
        return Ok(0);
    }

    // WP-702/702c: agent-dir MCP server config (absent file = no servers).
    // E5S12 slice B (`--no-mcp`, upstream: "no servers connect, and there
    // are no MCP tools or /mcp"): the config is not loaded at all — the
    // core hosts every MCP server itself (D13/E3S5), so this disables the
    // built-in MCP support completely.
    let mcp_config = if no_mcp {
        crate::corelog::line(
            "[core] --no-mcp: built-in MCP support disabled (no servers connect, no MCP tools)",
        );
        None
    } else {
        crate::config::load_mcp_config(&agent_dir).with_context(|| "loading agent mcp config")?
    };
    // WP-1103: project `.pi/` config under the trust gate — settings
    // merged over the agent-dir settings, project MCP merged into the
    // host-fed config (both no-ops for untrusted projects). Invalid
    // project files are rejected without breaking the session (upstream:
    // load errors are collected, never fatal); the messages are logged.
    let mut agent_config =
        match crate::config::merge_project_settings(agent_config.clone(), &cwd, project_trusted) {
            Ok(cfg) => cfg,
            Err(e) => {
                crate::corelog::line(&format!("[core] project settings rejected: {e}"));
                agent_config
            }
        };
    // E5S18 (P0-1): a fresh install (the default agent dir without
    // settings.json/auth.json) must not silently boot into the `fake` echo
    // model. Non-interactive runs fail with a typed, actionable error;
    // interactive runs get the first-run flow (below, before the TUI).
    // An explicit `--provider` (incl. `fake`) or a configured
    // `defaultProvider` is a made choice — no error.
    if !tui_mode
        && !bench
        && !list_sessions
        && !explicit_agent_dir
        && crate::first_run::is_fresh_default_install(&agent_dir, true)
        && provider_flag.is_none()
        && agent_config.default_provider.is_none()
    {
        bail!(
            "No model is configured — this looks like a fresh install ({} has no settings.json or auth.json).\n\
             Configure one:\n  \
             pi-rust auth login <provider>    (e.g. anthropic, openai, google; --no-browser prints the URL)\n  \
             or set \"defaultProvider\"/\"defaultModel\" in {}/settings.json\n  \
             or pass --provider <id> (and --model <id>)\n\
             (the fake test model needs --provider fake explicitly)",
            agent_dir.display(),
            agent_dir.display()
        );
    }
    let (mcp_config, mcp_warnings) = if no_mcp {
        (None, Vec::new())
    } else {
        crate::config::merge_project_mcp(mcp_config.clone(), &cwd, project_trusted)
    };
    for w in mcp_warnings {
        crate::corelog::line(&format!("[core] {w}"));
    }
    // E3S3/WP-1403: the core hosts the configured MCP servers itself (D13):
    // parse + validate here (an invalid entry is skipped with a logged
    // warning, never fatal — upstream load-error semantics). Since
    // E3S5/WP-1405 the core is the ONLY connector — the sidecar hosts no
    // MCP servers at all (its built-in mcp extension + mcpConfig path are
    // removed).
    let (mcp_host, mcp_parse_warnings) = crate::mcp::McpHost::new(mcp_config.as_ref(), &cwd);
    for w in mcp_parse_warnings {
        crate::corelog::line(&format!("[core] {w}"));
    }
    let mcp_host = Arc::new(mcp_host);
    // E5S9: server log messages (`notifications/message`) land in the agent
    // dir's mcp.log (upstream mcp.md; extensions/mcp/log.ts).
    if !no_mcp {
        crate::mcp::set_log_file(agent_dir.join("mcp.log"));
    }
    // The `mcp_servers_change` payload for the sidecar comes from the host
    // itself at fire time (`mcp_host.server_entries()`) — so it carries the
    // core's FULL set: the configured servers PLUS any extension-registered
    // servers that arrived via the `mcp_server_register` forward before the
    // session-start one-shot (E3S3: a user extension subscribing to it
    // still observes the core's set; since E3S5 the sidecar hosts no MCP
    // servers — the event is a pure notification).
    // WP-1401/E3S1: the agent dir's models.json — core-native custom
    // providers (the solheim case). Missing file = no-op; malformed = typed
    // error, the run continues with the bundled catalog (logged, not fatal).
    let models_json = match crate::models_json::load(&agent_dir) {
        Ok(m) => m,
        Err(e) => {
            crate::corelog::line(&format!("[core] {e} — continuing with the bundled catalog"));
            crate::models_json::ModelsJson::default()
        }
    };
    let models_json = Arc::new(models_json);
    // E5S12 (`--models`): resolve the startup scope before provider
    // selection — it may pick the startup model (an unknown pattern is a
    // typed error, upstream modelScopeDiagnostics).
    let scoped_models = match &models_flag {
        Some(pats) if !pats.is_empty() => resolve_model_scope(pats, &models_json, &plugins)?,
        _ => Vec::new(),
    };
    let explicit_model = model_id.is_some();
    let (provider_name, model_id) = crate::config::resolve_provider_flags(
        provider_flag.as_deref(),
        model_id.as_deref(),
        &agent_config,
    )?;
    // E5S12 (`--models`, upstream buildSessionOptions): without an explicit
    // --model, the default model wins only when it is in scope — otherwise
    // the first scoped model is selected (the pattern's optional
    // :<thinking> level rides along). With an explicit --model the scope
    // would only restrict cycling, which v0 does not have yet.
    let (provider_name, model_id, scope_thinking) = if explicit_model || scoped_models.is_empty() {
        (provider_name, model_id, None)
    } else {
        select_scoped_model(&provider_name, model_id, &scoped_models)
    };
    // S3: provider credentials come from env only; the fake driver needs none.
    // WP-701: a name unknown to the bundled registry may be an
    // extension-registered provider — no driver is built at startup; the
    // bridge routes it after `ready` (typed error if never registered).
    // WP-1401/E3S1: a core-native models.json provider (the agent dir's
    // models.json) gets the built-in OpenAI driver on the provider's
    // baseUrl + resolved apiKey — no sidecar needed.
    let builtin = crate::provider::is_builtin_provider(&provider_name);
    if !builtin && model_id.is_none() {
        anyhow::bail!("--provider {provider_name} (not a built-in provider) requires --model <id>");
    }
    // E5S12: --api-key — the non-persistent override for THIS run only
    // (upstream setRuntimeApiKey): it replaces the stored/env key at driver
    // build and is never written to auth.json. It needs a real model (the
    // fake driver has no api key).
    // E5S12 bug round 1: an empty/whitespace key used to reach the driver
    // and fail at runtime with a provider 401 — bail here with the typed
    // parse error instead (before any session file or driver exists).
    if api_key_flag.as_deref().is_some_and(|k| k.trim().is_empty()) {
        bail!("--api-key requires a non-empty value");
    }
    if api_key_flag.is_some() && model_id.is_none() {
        bail!("--api-key requires a model selected via --provider/--model or --models (the fake driver has no api key)");
    }
    // E5S13 bug round 1: the retry + cache-warming wire state, resolved
    // ONCE from the merged settings (agent dir + trusted project) — every
    // driver build (startup here, runtime swaps via `Core::wire_policy`)
    // carries it instead of re-reading the agent-dir file.
    let wire = crate::provider::wire_policy(&agent_config);
    let provider: Option<ProviderDriver> =
        if let Some(owner) = models_json.owner(&provider_name, model_id.as_deref().unwrap_or("")) {
            Some(crate::models_json::build_driver(
                owner,
                model_id.as_deref().unwrap(),
                &agent_dir,
                api_key_flag.as_deref(),
                &wire,
            )?)
        } else if let Some(pl) = plugins.provider(&provider_name).cloned() {
            if api_key_flag.is_some() {
                crate::corelog::line(
                "[core] --api-key is not applied to provider plugins (they own their credentials)",
            );
            }
            // E4S1: a provider plugin — the core serves it itself (the
            // vtable stream, never the bridge; same ownership as
            // models.json/kimi-coding).
            Some(plugins.driver(&pl, model_id.as_deref(), &agent_dir)?)
        } else if builtin {
            build_provider_keyed(
                &provider_name,
                model_id.as_deref(),
                &agent_dir,
                api_key_flag.as_deref(),
                &wire,
            )?
        } else {
            None
        };
    // A models.json provider the core cannot serve natively: typed error,
    // no crash (E3S1) — the model is unknown to the provider, or its
    // effective api has no core driver (E5S7: every SUPPORTED_APIS family
    // streams; anything else is a typed rejection).
    if provider.is_none()
        && !builtin
        && model_id.is_some()
        && models_json.provider(&provider_name).is_some()
    {
        let mid = model_id.as_deref().unwrap();
        let def = models_json.provider(&provider_name).unwrap();
        if !def.models.iter().any(|m| m.id == mid) {
            anyhow::bail!("model {mid} is not defined in models.json provider {provider_name}");
        }
        // The model's EFFECTIVE api (model-level over provider-level, E5S7).
        let api = def
            .models
            .iter()
            .find(|m| m.id == mid)
            .and_then(|m| {
                if m.api.is_empty() {
                    None
                } else {
                    Some(m.api.as_str())
                }
            })
            .or(def.api.as_deref());
        match api {
            Some(api) => anyhow::bail!(
                "models.json provider {provider_name} uses api {api:?}, which the core cannot stream (supported wire APIs: {})",
                crate::models_json::SUPPORTED_APIS.join(", ")
            ),
            None => anyhow::bail!(
                "models.json provider {provider_name} has no `api` (set it at provider or model level)"
            ),
        }
    }
    let fake_mode = builtin && provider.is_none();
    // E5S12 bug round 1: the fake provider has no api-key seam at all
    // (build_provider_keyed returns no driver for it), so --api-key was
    // silently ignored — warn like the plugin path does instead of
    // dropping the key without a word.
    if api_key_flag.is_some() && fake_mode {
        crate::corelog::line(
            "[core] warning: --api-key is ignored for the fake provider (it has no api key)",
        );
    }
    // E5S2 + E5S12: the initial thinking level — the CLI --thinking wins,
    // then the --models pattern's :<thinking> level, then the config
    // defaultThinkingLevel; it must reach the driver (built without one) —
    // same source the Core model tuple below is initialized with.
    let effective_thinking = thinking_flag
        .clone()
        .or(scope_thinking)
        .or_else(|| agent_config.default_thinking_level.clone());
    if let (Some(d), Some(l)) = (provider.as_ref(), effective_thinking.as_deref()) {
        d.set_thinking_level(Some(l));
    }
    let initial_model = if fake_mode {
        json!({"id":"fake","provider":"fake"})
    } else {
        json!({"id":model_id,"provider":provider_name})
    };
    let mut model_label = format!(
        "{}/{}",
        initial_model
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("?"),
        initial_model
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("?")
    );

    // S8: --image requires an image-capable registry model (openai/anthropic
    // drivers emit the wire parts; other drivers drop images).
    if !image_paths.is_empty() {
        if fake_mode {
            // E5S10: the fake driver is the test double — the attachment
            // never reaches a model, but the TUI still renders it inline
            // (kitty/iterm2) where the terminal supports it; the model
            // side stays a no-op (extract_text skips image blocks).
            crate::corelog::line(
                "[core] warning: --image with the fake driver — the image is not sent to any model (the TUI displays the attachment inline)",
            );
        } else {
            let model_str = model_id.as_deref().unwrap_or_default();
            // WP-1401: the bundled catalog first, then core-native models.json.
            let m = match crate::registry::ModelRegistry::bundled().resolve(&provider_name, model_str)
        {
            Some(m) => m.clone(),
            None => models_json
                .model(&provider_name, model_str)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "--image: model {provider_name}/{model_str} not in the registry (bundled catalog or models.json)"
                    )
                })?,
        };
            if !m.input.iter().any(|i| i == "image") {
                anyhow::bail!("--image: model {provider_name}/{model_str} does not accept image input (input: {})", m.input.join(", "));
            }
            if provider_name != "openai" && provider_name != "anthropic" {
                // OpenAI-compatible providers carry the OpenAI wire; anthropic is
                // native. Other v0 drivers do not emit image parts.
                let is_openai_wire = provider_name == "openai"
                || crate::provider::compat_family_base(&provider_name).is_some()
                || provider_name == "azure"
                || provider_name.starts_with("cloudflare")
                // E3S4: kimi-coding is OpenAI wire (openai-completions).
                || provider_name == "kimi-coding"
                || models_json.owner(&provider_name, model_str).is_some();
                if !is_openai_wire {
                    anyhow::bail!(
                        "--image: provider {provider_name} does not support image input in v0"
                    );
                }
            }
        }
    }

    // E5S12 (upstream createSessionManager order): --no-session (in-memory)
    // > --fork > --session > --resume > --continue > --session-id >
    // default create. Effective session dir: --session-dir flag >
    // PI_CODING_AGENT_SESSION_DIR env > settings `sessionDir` (E5S21) >
    // the default per-cwd dir (cli.md precedence, documented in
    // docs/cli-reference.md).
    let cwd_s = cwd.to_string_lossy().into_owned();
    let default_session_file = || {
        // E5S21: a sessionDir holds files directly (the upstream flat
        // layout); else the default per-cwd dir.
        let dir = match crate::config::normalized_session_dir(session_dir.as_deref()) {
            Some(custom) => custom,
            None => agent_dir
                .join("sessions")
                .join(crate::session::encode_cwd(&cwd_s)),
        };
        std::fs::create_dir_all(&dir).ok();
        let ts = crate::session::now_iso().replace(':', "-");
        dir.join(format!("{}_{}.jsonl", ts, uuid::Uuid::new_v4()))
    };
    let session = Arc::new(if no_session {
        // Upstream SessionManager.inMemory: no file is ever written; the
        // --session-id (when given) is honored.
        Session::in_memory(
            &cwd_s,
            session_id
                .as_deref()
                .unwrap_or(&uuid::Uuid::new_v4().to_string()),
        )
    } else if let Some(r) = &fork_ref {
        if let Some(id) = &session_id {
            if find_session_by_id(&agent_dir, session_dir.as_deref(), id).is_some() {
                bail!("session already exists with id '{id}'");
            }
        }
        let old = resolve_session_ref(&agent_dir, session_dir.as_deref(), r)?;
        let dir = old
            .parent()
            .context("forked session file has no parent dir")?;
        let ts = crate::session::now_iso().replace(':', "-");
        let new_id = session_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        Session::fork(
            &old,
            &dir.join(format!("{}_{}.jsonl", ts, new_id)),
            session_id.as_deref(),
        )
        .context("forking session")?
    } else if let Some(r) = &session_ref {
        Session::load(&resolve_session_ref_partial(
            &agent_dir,
            session_dir.as_deref(),
            r,
        )?)
        .context("opening session")?
    } else if let Some(r) = &resume_ref {
        Session::load(&resolve_session_ref(&agent_dir, session_dir.as_deref(), r)?)
            .context("resuming session")?
    } else if continue_flag {
        match most_recent_for_cwd(&agent_dir, session_dir.as_deref(), &cwd_s) {
            Some(f) => Session::load(&f).context("resuming session")?,
            // Upstream continueRecent: no recent session for the cwd → a
            // new one (not an error).
            None => {
                Session::create(default_session_file(), &cwd_s).context("creating session file")?
            }
        }
    } else if let Some(id) = &session_id {
        match find_session_by_id(&agent_dir, session_dir.as_deref(), id) {
            Some(f) => Session::load(&f).context("opening session")?,
            None => {
                eprintln!(
                    "[core] warning: no session found with id '{id}'; creating a new session with that id"
                );
                let dir = match crate::config::normalized_session_dir(session_dir.as_deref()) {
                    Some(custom) => custom,
                    None => agent_dir
                        .join("sessions")
                        .join(crate::session::encode_cwd(&cwd_s)),
                };
                std::fs::create_dir_all(&dir).ok();
                let ts = crate::session::now_iso().replace(':', "-");
                Session::create_id(dir.join(format!("{}_{}.jsonl", ts, id)), &cwd_s, id)
                    .context("creating session file")?
            }
        }
    } else {
        let sf = session_file.unwrap_or_else(default_session_file);
        if sf.exists() {
            Session::load(&sf).context("resuming session")?
        } else {
            Session::create(sf, &cwd_s).context("creating session file")?
        }
    });
    // E5S12: -n/--name — the session display name at start (upstream
    // appendSessionInfo right after session creation; the same sanitized
    // session_info entry the WP4a set-name path writes). The
    // empty/whitespace validation runs in the flag-conflict block above,
    // BEFORE the session block — never after a session file exists.
    if let Some(name) = &name_flag {
        session.set_name(Some(name.clone()));
    }

    // WP-1208 (ADR 0004): the core OWNS extension discovery — it scans
    // `<cwd>/.pi/extensions` (project scope) → `<agentDir>/extensions`
    // (agent scope) → each `--extension-dir` in order (CLI scope) and
    // classifies each candidate: a directory with a `pi-ext.toml` manifest
    // → a Rust peer (spawned below), TS shapes → the explicit sidecar list
    // (v7 `init.extensions`). A missing/invalid manifest or bin is a clean
    // diagnostic + skip (the other extensions still load); project-scope
    // Rust peers are inert unless the project is trusted (the WP-1102
    // resolution, reused — no fork of the trust gate).
    // E5S12 slice B: the `-e/--extension` paths join the CLI scope (after
    // the `--extension-dir` values); `-ne/--no-extensions` skips the
    // project + agent discovery (the explicit CLI paths still load).
    let mut cli_ext_dirs = ext_dirs.clone();
    cli_ext_dirs.extend(
        resolve_resource_paths(&cwd, &extensions_flag)
            .iter()
            .map(|p| p.to_string_lossy().into_owned()),
    );
    let discovery = crate::discovery::discover_scoped(
        &cwd,
        &agent_dir,
        &cli_ext_dirs,
        project_trusted,
        no_extensions,
    );
    for d in &discovery.diagnostics {
        crate::corelog::line(&format!("[core] extension discovery: {d}"));
    }

    // WP-1210: the Rust-only sidecar-skip rule — when NO TS extension is
    // discovered but Rust-native work exists (Rust user peers or a packed
    // `core-ext/` dir), the sidecar is not spawned at all (no Node
    // process). A run without any extensions still spawns the sidecar
    // (its js/ts built-ins keep working until their own core-native
    // stories). The pre-scan is file-based: the dev tree's `core-ext/`
    // source dirs carry no `libpi-ext-*` libraries and never trigger it.
    let core_ext_dir = crate::coreext::find_core_ext_dir(&cwd);
    let rust_only = discovery.ts.is_empty()
        && (!discovery.rust.is_empty()
            || core_ext_dir
                .as_ref()
                .is_some_and(|d| crate::coreext::has_packed_libraries(d)));

    let node = std::env::var("PI_RUST_NODE").unwrap_or_else(|_| "node".into());
    let sidecar = if rust_only {
        None
    } else {
        Some(find_sidecar(&cwd)?)
    };
    let mut sidecar_args: Vec<String> = Vec::new();
    for d in &ext_dirs {
        // Absolute paths keep the sidecar's extension discovery cwd-independent.
        let p = PathBuf::from(d);
        let abs = if p.is_absolute() { p } else { cwd.join(&p) };
        sidecar_args.push("--extension-dir".into());
        sidecar_args.push(abs.to_string_lossy().into());
    }
    sidecar_args.push("--agent-dir".into());
    sidecar_args.push(agent_dir.to_string_lossy().into());

    // TUI mode owns the terminal: the sidecar's stderr and the core's own
    // diagnostic lines must not corrupt the screen — both go to a log file
    // in the agent dir.
    // shortcut: the sink-setup error line itself stays on stderr (rare, pre-TUI).
    let tui_log = tui_mode.then(|| agent_dir.join(crate::corelog::TUI_LOG_FILE));
    let sidecar_stderr = match &tui_log {
        Some(p) => match std::fs::File::create(p) {
            Ok(f) => {
                crate::corelog::set_log_file(p);
                Stdio::from(f)
            }
            Err(e) => {
                eprintln!("[core] tui stderr log: {e}");
                Stdio::inherit()
            }
        },
        None => Stdio::inherit(), // sidecar logs pass through to the core's stderr
    };
    // WP-1208: a Rust extension peer's stderr — the same routing as the
    // sidecar's (the TUI log, appended; otherwise inherited).
    let peer_stderr = || match &tui_log {
        Some(p) => match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            Ok(f) => Stdio::from(f),
            Err(_) => Stdio::inherit(),
        },
        None => Stdio::inherit(),
    };
    crate::corelog::line(&format!(
        "[core] spawning sidecar: {node} {}",
        sidecar
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(skipped: Rust-only run — no TS extensions)".into())
    ));
    // E5S12 slice B (`--verbose`): the resolved startup configuration on
    // the core log (pi-rust has no quietStartup setting to override — the
    // headless corelog is always on; this is the extra detail the flag
    // asks for). `--tui-mode regular`: the pi-rust TUI is fullscreen-only
    // in v0 (a warning, not a failure).
    if verbose {
        let mode = format!("{:?}", out_mode.unwrap_or(crate::agent::OutputMode::Ndjson));
        crate::corelog::line(&format!(
            "[core] verbose: agent dir {} | sidecar {} | model {} | extensions: {} TS + {} Rust | mode {} | session {}",
            agent_dir.display(),
            sidecar
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(skipped)".into()),
            model_label,
            discovery.ts.len(),
            discovery.rust.len(),
            mode,
            session.path().display(),
        ));
    }
    if tui_mode_flag.as_deref() == Some("regular") {
        crate::corelog::line(
            "[core] warning: --tui-mode regular is not supported (the pi-rust TUI is fullscreen-only in v0) — using fullscreen",
        );
    }

    // WP-610: the NDJSON-on-stdout contract applies to the default headless
    // mode only; --print/--mode json keep stdout clean (their own streams).
    let log = EventLog::start(
        !tui_mode
            && out_mode != Some(crate::agent::OutputMode::Text)
            && out_mode != Some(crate::agent::OutputMode::Json)
            && out_mode != Some(crate::agent::OutputMode::Rpc),
    );
    let fail: Arc<Mutex<Option<String>>> = Arc::default();
    let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    // WP-604: blocking ui dialog requests for the TUI (headless: unused,
    // the default-answers path handles them in the event task).
    let (ui_tx, ui_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    // WP-702: drain barrier between the agent loop and the event task
    // (tools_changed must be applied before the tool set is read).
    let (tools_sync_tx, tools_sync_rx) = tokio::sync::mpsc::unbounded_channel();

    // Child inherits the core's cwd (upstream: ctx.cwd = project dir).
    // WP-1401/E3S1: a sidecar spawn failure does NOT kill the run —
    // protocol: it leaves the core `stopped` (no extensions, built-ins
    // only). The core-native models.json providers and the built-in
    // providers keep working; extension providers are unavailable.
    let (client, events_rx, sidecar_spawned) = match &sidecar {
        None => {
            // WP-1210: the Rust-only run — no TS extension means the
            // sidecar provides nothing; no Node process is spawned (the
            // sidecar's js/ts built-ins are unavailable on a Rust-only
            // run until their own core-native stories). The dead client
            // keeps the existing "sidecar unavailable" protocol path
            // (ready = Null, decisions resolve to protocol defaults).
            crate::corelog::line(
                "[core] Rust-only run (no TS extensions) — sidecar not started; no Node process",
            );
            let (client, events_rx) = BridgeClient::dead();
            (client, events_rx, false)
        }
        Some(sidecar) => {
            match transport::spawn(&node, sidecar, &sidecar_args, &cwd, sidecar_stderr).await {
                Ok((child, tx, rx)) => {
                    let (client, events_rx) = BridgeClient::connect(child, tx, rx);
                    (client, events_rx, true)
                }
                Err(e) => {
                    crate::corelog::line(&format!(
                        "[core] sidecar spawn failed: {e} — continuing without extensions (bridge stopped)"
                    ));
                    let (client, events_rx) = BridgeClient::dead();
                    (client, events_rx, false)
                }
            }
        }
    };
    let client = Arc::new(client);

    // WP-1208: spawn the discovered Rust peers (one process per extension,
    // ADR 0001) over the same bridge transport as the sidecar. They join
    // the runtime in discovery order (project → agent → CLI, alphabetical
    // within each dir — the architecture order after the sidecar). A spawn
    // failure is a clean diagnostic + skip (crash isolation: the run and
    // the other extensions continue).
    let mut user_peers: Vec<(
        Arc<BridgeClient>,
        tokio::sync::mpsc::UnboundedReceiver<Value>,
        String,
    )> = Vec::new();
    for peer in &discovery.rust {
        crate::corelog::line(&format!(
            "[core] spawning Rust extension {} ({})",
            peer.manifest.name,
            peer.bin.display()
        ));
        match transport::spawn_cmd(&peer.bin, &[], &cwd, peer_stderr()).await {
            Ok((child, tx, rx)) => {
                let (client, rx) = BridgeClient::connect(child, tx, rx);
                user_peers.push((Arc::new(client), rx, peer.dir.display().to_string()));
            }
            Err(e) => {
                crate::corelog::line(&format!(
                    "[core] Rust extension {} ({}) spawn failed: {e} — skipped (the other extensions still load)",
                    peer.manifest.name,
                    peer.dir.display()
                ));
            }
        }
    }
    let user_peer_count = user_peers.len();

    // WP-1207: the N-peer bridge runtime. The sidecar is peer #0 (its
    // `events_rx` from connect/dead); the discovered Rust peers join as
    // further peers, in discovery order (WP-1208). The event loop and the
    // agent loop talk to the runtime (fan-out, decision combination,
    // per-peer state), never to a single client. The per-peer pumps are
    // started here and feed the ONE tagged event stream.
    let (rt, events_rx, sidecar_ready_rx) = crate::bridge::BridgeRuntime::new(
        // WP-1210: the placeholder in-core registry — the cli installs the
        // loaded one (`set_core`) right after the `Core` exists (the
        // `CoreExtHost` needs it), still before the first session event.
        crate::coreext::placeholder_registry(),
        client,
        events_rx,
        "sidecar".into(),
        user_peers,
    );
    let rt = Arc::new(rt);

    // Handshake: init → success response → ready event → state Running.
    // WP-505: a headless core advertises no UI methods — the sidecar then
    // keeps the upstream noOp UI context (hasUI=false) and extensions take
    // their no-UI defaults (upstream print-mode behavior). The TUI client
    // (M6/WP-604) advertises its methods to get the dialog wiring.
    let ui_methods = if tui_mode {
        json!(["select", "confirm", "input", "editor", "notify", "custom"])
    } else {
        json!([])
    };
    // WP-705: the resolved keybinding table (upstream schema + user file)
    // goes to the sidecar for the extension-shortcut precedence resolution
    // and to the TUI for dispatch; an invalid file falls back to defaults
    // (the TUI then shows the error in the status bar).
    let (kb, kb_error) = match crate::tui::keybindings::KeybindingManager::load(&agent_dir) {
        Ok(kb) => (kb, None),
        Err(e) => {
            crate::corelog::line(&format!("[core] keybindings: {e}"));
            (
                crate::tui::keybindings::KeybindingManager::default(),
                Some(e),
            )
        }
    };
    // WP-1208: protocol v7 — the v6 wire + `init.extensions` (the core's
    // explicit TS list; the sidecar loads exactly it, own discovery
    // disabled). The Rust peers receive the same v7 init (they ignore the
    // sidecar-only `extensions` field — pinned by pi-ext's v7 test).
    let mut init =
        json!({"protocolVersion":7,"capabilities":{"ui":ui_methods,"timeoutMs":INIT_TIMEOUT_MS}});
    // E3S5/WP-1405 (D13 final form): no `mcpConfig` in init any more — the
    // core hosts every configured server itself (including the
    // `oauth`/`auth` ones it skips with a warning, D17) and the sidecar's
    // registration path is gone.
    // WP-1102 (D2): the trust gate for project-scoped resources (the sidecar
    // excludes project extensions when untrusted).
    init["projectTrusted"] = json!(project_trusted);
    // WP-1208 (v7): the core's discovered TS list — the sidecar loads
    // EXACTLY these (its own discovery is disabled for v7 inits). Project
    // scope is included; the sidecar's `projectTrusted` gate excludes it
    // when untrusted (unchanged behavior).
    init["extensions"] = Value::Array(
        discovery
            .ts
            .iter()
            .map(|p| json!({ "path": p.to_string_lossy().into_owned(), "kind": "ts" }))
            .collect(),
    );
    // WP-705: resolved action -> keys (the sidecar runs upstream
    // getShortcuts against this table).
    let mut kb_map = serde_json::Map::new();
    for a in crate::tui::keybindings::valid_actions() {
        kb_map.insert(a.clone(), json!(kb.get_keys(&a)));
    }
    init["keybindings"] = Value::Object(kb_map);
    // WP-1401/E3S1: an init failure (the sidecar died before completing the
    // handshake) is not fatal either — the core continues `stopped`:
    // built-ins + core-native providers only, extension providers
    // unavailable (every write drops to its protocol default).
    match rt.sidecar_client().request_init("init", init.clone()).await {
        Decision::Response(r) if r.get("success") == Some(&json!(true)) => {}
        Decision::Response(r) => crate::corelog::line(&format!(
            "[core] sidecar init failed: {} — continuing without extensions (bridge stopped)",
            r.get("error").and_then(Value::as_str).unwrap_or("?")
        )),
        Decision::Unavailable => {
            if sidecar_spawned {
                crate::corelog::line(
                    "[core] sidecar init unanswered — continuing without extensions (bridge stopped)",
                );
            }
            // The Rust-only run never spawned the sidecar — no diagnostic.
        }
    }

    // WP-1401/E3S1: the core-native models.json models for the TUI model
    // picker (the effective registry itself is built lazily — see
    // `Core::registry`; the bundled catalog must not parse at startup,
    // WP-905 idle-RSS baseline). The WP-1210 core-ext-registered models
    // join AFTER `load_core_exts`/`set_core` below (they only exist once
    // the in-process registry is installed — the TUI is constructed
    // after that, so the picker sees them).
    let mut extra_models = models_json.core_models();
    extra_models.extend(plugins.all_models());
    // E5S4 part 2: the startup tool selection (upstream sdk.ts) — the
    // `defaultTools` setting + the `--tools`/`--exclude-tools`/
    // `--no-builtin-tools`/`--no-tools` flags. A malformed `--tools` list
    // is a startup error (upstream diagnostics → exit 1).
    let cli_tools: Option<Vec<String>> = match tools_flag {
        Some(list) => {
            let entries: Vec<String> = list
                .split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
            if let Some(err) = crate::tools::tool_list_error(&entries) {
                bail!("--tools: {err}");
            }
            Some(entries)
        }
        None => None,
    };
    let exclude_tools: Option<Vec<String>> = exclude_tools_flag.as_deref().map(|list| {
        list.split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect()
    });
    let tool_selection = Arc::new(crate::tools::compute_tool_selection(
        agent_config.default_tools.clone(),
        cli_tools,
        exclude_tools,
        no_tools,
        no_builtin_tools,
    ));
    let ctx = Arc::new(Core {
        rt: rt.clone(),
        session: session.clone(),
        models_json: models_json.clone(),
        plugins: plugins.clone(),
        registry_slot: Arc::default(),
        skills: Arc::new(skills.clone()),
        log: log.clone(),
        fail: fail.clone(),
        model: Arc::new(Mutex::new((initial_model, effective_thinking.clone()))),
        msg_tx: msg_tx.clone(),
        done: Mutex::new(Some(done_tx)),
        provider: Arc::new(Mutex::new(provider)),
        agent_dir: Arc::new(agent_dir.clone()),
        usage_total: Arc::default(),
        run_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        cost_total: Arc::default(),
        tui: tui_mode,
        project_trusted,
        mcp: mcp_host.clone(),
        ui_tx,
        tools_sync_tx,
        compact_override,
        // E5S21: the settings `compaction` knobs + `shellPath` (already
        // `~`-expanded) for the bash tool.
        compaction_settings: agent_config.compaction.clone(),
        // E5S13 bug round 1: the resolved wire state (merged settings).
        wire_policy: wire.clone(),
        shell_path: crate::config::expand_tilde(agent_config.shell_path.as_deref()),
        codemode_settings: agent_config.codemode.clone(),
        active_tools: Mutex::new(None),
        // E5S12 slice B: the CLI prompt/context overrides (run_prompt_parts
        // resolves them per run — the same seam as the SYSTEM.md discovery
        // they replace).
        system_prompt_override: system_prompt_flag,
        append_system_prompt,
        no_context_files,
        tool_selection,
        out_mode: out_mode.unwrap_or(crate::agent::OutputMode::Ndjson),
        // WP10/E5S3: the runtime queue-mode store + the auto-compaction
        // switch (seeded from the settings `compaction.enabled`).
        queue_modes: Arc::new(Mutex::new((
            "one-at-a-time".to_string(),
            "one-at-a-time".to_string(),
        ))),
        auto_compaction: Arc::new(std::sync::atomic::AtomicBool::new(!matches!(
            agent_config.compaction.as_ref().and_then(|s| s.enabled),
            Some(false)
        ))),
        is_compacting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        // WP11/E5S14: the CLI/TUI/RPC surfaces never register in-process
        // tools — the embedding SDK (src/sdk.rs) is the only population.
        custom_tools: std::sync::Mutex::new(Vec::new()),
        text_final: Arc::default(),
        json_tx: {
            if matches!(
                out_mode,
                Some(crate::agent::OutputMode::Json) | Some(crate::agent::OutputMode::Rpc)
            ) {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(
                    String,
                    Option<tokio::sync::oneshot::Sender<()>>,
                )>();
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    let mut out = tokio::io::BufWriter::new(tokio::io::stdout());
                    while let Some((line, ack)) = rx.recv().await {
                        // The empty line is the shutdown sentinel: it acks
                        // without writing, so every line sent before it is
                        // written+flushed when its ack lands.
                        if !line.is_empty() {
                            let _ = out
                                .write_all(format!("{}\n", line.trim_end()).as_bytes())
                                .await;
                            let _ = out.flush().await;
                        }
                        if let Some(a) = ack {
                            let _ = a.send(());
                        }
                    }
                });
                Some(tx)
            } else {
                None
            }
        },
        self_weak: std::sync::OnceLock::new(),
    });
    // E5S17 bug round 2: the codemode nested-call deadline race spawns its
    // dispatch task — the task upgrades this self-reference (see Core::self_weak).
    let _ = ctx.self_weak.set(Arc::downgrade(&ctx));
    // WP-610: the json stream opens with the session header (upstream parity).
    if ctx.out_mode == crate::agent::OutputMode::Json {
        if let Some(h) = session.header() {
            ctx.json_tx
                .as_ref()
                .unwrap()
                .send((h.to_string(), None))
                .ok();
        }
    }
    // WP-1210 (ADR 0006): in-process core extensions — loaded after config
    // + trust resolution (the discovery above) and BEFORE the first
    // session event (the event_task is spawned below): every library is
    // manifest-gated (sha256 + apiVersion), `dlopen`ed in name order, a
    // faulted one is skipped + logged (the session continues), and the
    // registry becomes the architecture order's FIRST slot (before the
    // sidecar and the user peers). No packed `core-ext/` dir = an empty
    // registry (the dev mode — the repo's core-ext/ source dirs carry no
    // libraries).
    {
        let (core_reg, _core_ext_dir, core_report) =
            crate::coreext::load_core_exts(&ctx, &cwd, ext_flags);
        rt.set_core(core_reg);
        for line in &core_report {
            crate::corelog::line(&format!("[core] {line}"));
        }
    }
    // WP-1210 (bug fix): the core-ext-registered models join the TUI
    // model picker NOW — after `set_core`, the moment the in-process
    // registry is installed (the pre-load merge could only see the
    // placeholder's empty core slot, so a core-ext provider model never
    // appeared in the picker). The runtime's architecture-order
    // aggregation, the same seam as commands/shortcuts.
    extra_models.extend(
        rt.ext_models()
            .values()
            .filter_map(|m| serde_json::from_value::<crate::registry::Model>(m.clone()).ok()),
    );
    // WP-1207: one event task for all peers; the runtime's per-peer pumps
    // feed it tagged (peer, line) events.
    tokio::spawn(crate::agent::event_task(
        events_rx,
        tools_sync_rx,
        ctx.clone(),
    ));
    tokio::spawn(crate::agent::agent_task(ctx.clone(), msg_rx));
    // WP-1401/E3S1: no `ready` (spawn failed, or the sidecar died before
    // the handshake) → null payload; the run continues with built-ins +
    // core-native providers (protocol: `stopped`). Extension-registered
    // providers are simply unavailable. A spawn that failed outright never
    // handshakes — no waiting.
    let ready = if sidecar_spawned {
        match tokio::time::timeout(Duration::from_millis(INIT_TIMEOUT_MS), sidecar_ready_rx).await {
            Ok(Ok(r)) => r,
            _ => {
                crate::corelog::line(
                    "[core] no sidecar `ready` — continuing without extensions (bridge stopped)",
                );
                Value::Null
            }
        }
    } else {
        Value::Null
    };
    if !ready.is_null() && ready.get("apiVersion").and_then(Value::as_u64) != Some(0) {
        bail!("sidecar apiVersion != 0");
    }
    // WP-701: a startup --provider unknown to the bundled registry, to
    // models.json and to the provider plugins must have been registered by
    // an extension — typed error before the run starts (no silent
    // fake-driver fallback). WP-1401: core-native models.json providers
    // skip the check — the core serves them itself; E4S1: provider plugins
    // the same way. With the sidecar unavailable the check is impossible
    // and extension providers are unavailable.
    if !builtin
        && models_json.provider(&provider_name).is_none()
        && plugins.provider(&provider_name).is_none()
    {
        // WP-1210: the verified set is the runtime's ext models — the
        // sidecar's (from `ready`) AND the in-process core-ext ones.
        let key = format!("{provider_name}/{}", model_id.as_deref().unwrap_or(""));
        if !rt.ext_models().contains_key(&key) {
            if ready.is_null() {
                anyhow::bail!(
                    "provider {provider_name} is not a built-in or models.json provider, and the sidecar is unavailable (extension-registered providers cannot be verified)"
                );
            }
            bail!("provider {key} is not a built-in provider and was not registered by an extension (check --extension-dir)");
        }
    }
    for e in ready
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        crate::corelog::line(&format!("[core] extension load error: {e}"));
    }
    // WP-1208: init each discovered Rust peer with the SAME v7 init and
    // wait for its `ready` (bounded by the init timeout) so a trusted peer
    // is loaded and its tools present before the session starts (the
    // acceptance “trust granted → loads and works”). A peer that fails
    // init or never readies is a clean diagnostic + skip (crash isolation:
    // the run and the other extensions continue); a peer that readies even
    // later still gets the WP-1207 late-handshake `session_start` catch-up.
    for i in 1..(1 + user_peer_count) {
        match rt.peer_client(i).request_init("init", init.clone()).await {
            Decision::Response(r) if r.get("success") == Some(&json!(true)) => {
                let Some(rx) = rt.take_peer_ready_rx(i) else {
                    continue;
                };
                match tokio::time::timeout(Duration::from_millis(INIT_TIMEOUT_MS), rx).await {
                    Ok(Ok(_ready)) => {}
                    Ok(Err(_)) => crate::corelog::line(&format!(
                        "[core] Rust extension peer {i} ready channel closed — continuing without it"
                    )),
                    Err(_) => crate::corelog::line(&format!(
                        "[core] Rust extension peer {i} did not become ready in {INIT_TIMEOUT_MS} ms — continuing without it"
                    )),
                }
            }
            Decision::Response(r) => crate::corelog::line(&format!(
                "[core] Rust extension peer init failed: {} — skipped (the run continues)",
                r.get("error").and_then(Value::as_str).unwrap_or("?")
            )),
            Decision::Unavailable => crate::corelog::line(
                "[core] Rust extension peer init unanswered — skipped (the run continues)",
            ),
        }
    }
    // WP-1216 bug fix 2: the session starts with the BUILT-IN tool set —
    // the core-level `session_start` reset, BEFORE the extensions run
    // their `session_start` handlers (a core-ext's resume-restore runs
    // on a clean slate; a previous session's `set_active_tools`
    // override — e.g. a plan-mode filter or a faulted extension's set
    // left in flight — never leaks into this session).
    crate::agent::reset_active_tools(&ctx);
    // The startup events go to EVERY subscribed peer (sidecar AND Rust
    // peers) — regardless of whether the sidecar itself is ready: a
    // Rust-only run (sidecar dead) must still deliver `session_start` to a
    // ready Rust peer (WP-1208). A peer that is not ready yet gets the
    // late-handshake catch-up instead (below).
    if rt.any_subscribed("session_start") {
        // WP-1216: the session's persisted entries ride along (the core
        // target's `ctx.sessionManager.getEntries()` — the resume-restore
        // scan reads the plan-mode state + the post-execute-marker
        // completions from it; a late peer's catch-up in `on_ready`
        // carries them the same way).
        let entries = ctx.session.entries();
        rt.fan_out(
            json!({"type":"session_start","event":{"type":"session_start","reason":"startup","entries":entries}}),
        );
    }
    // E3S3 (D13): forward the core-owned servers as mcp_servers_change, so
    // an extension subscribing to it still sees the change (the sidecar
    // used to emit it on registration at init). E3S5 follow-up: the host's
    // full set — configured + extension-registered (the
    // `mcp_server_register` forward) — for observable parity. Delivered to
    // every subscribed peer (sidecar and Rust), not just the sidecar.
    if !mcp_host.is_empty() {
        rt.fan_out(
            json!({"type":"mcp_servers_change","event":{"type":"mcp_servers_change","servers":mcp_host.server_entries()}}),
        );
    }
    if ready.is_null() {
        // No handshake: the bridge stays `stopped` (or `degraded` when the
        // sidecar died mid-handshake) — writes drop to protocol defaults.
        crate::corelog::line("[core] sidecar unavailable — built-ins + core-native providers only");
    } else {
        // WP-1207: state is runtime-managed (on_ready set the sidecar
        // Running; nothing to set here).
        let ev = rt.sidecar_events();
        crate::corelog::line(&format!("[core] running: subscribed events {ev:?}"));
    }
    // The session has started from here on (sidecar available or not) — a
    // peer whose `ready` arrives later (late handshake) gets the
    // `session_start` catch-up in `on_ready` so its handlers see the same
    // session context as an early peer (WP-1207 bug fix).
    rt.mark_session_started();
    // E3S3: the core's session-start connect for its configured servers
    // (upstream: the mcp extension connects on session_start) — with or
    // without the sidecar; connections run in the background and their
    // tools appear as they land (declared on the next turn build).
    mcp_host.start();

    // WP-905: --bench — measure at idle (no model I/O), print one JSON line,
    // then fall through: no runs are seeded, so the normal shutdown path
    // ends the process.
    if bench {
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let rss_mb = bench_rss_mb();
        let cycles = 200u32;
        let bt = std::time::Instant::now();
        for _ in 0..cycles {
            let req = json!({"event":{"type":"before_agent_start","messageType":"user","prompt":"bench"},
                "systemPrompt":"","systemPromptOptions":{"cwd":"","selectedTools":[],"sections":{}}});
            let _ = rt.decision("before_agent_start", req).await;
        }
        let eps = cycles as f64 / bt.elapsed().as_secs_f64().max(1e-9);
        println!(
            "{}",
            json!({"cold_start_ms": (cold_ms * 10.0).round() / 10.0,
                   "idle_rss_mb": rss_mb,
                   "bridge_events_per_sec": (eps * 10.0).round() / 10.0})
        );
    }

    // WP-705: extension shortcuts + the sidecar's conflict diagnostics,
    // which the core surfaces on stderr like upstream prints them.
    // WP-1210 gap fix: the list comes from the runtime's architecture-order
    // aggregation (core extensions → sidecar → user peers) instead of the
    // sidecar's `ready` payload alone — a core extension's registered
    // shortcuts reach the TUI's keybinding loop through the SAME path as a
    // peer's (the dispatch — `rt.request` — already routed them core-first;
    // now the TUI-facing list does too).
    let ext_shortcuts: Vec<(String, String)> = rt
        .shortcuts()
        .into_iter()
        .map(|(key, description)| (key, description.unwrap_or_default()))
        .collect();
    for d in ready
        .get("shortcutDiagnostics")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(m) = d.as_str() {
            crate::corelog::line(&format!("[core] {m}"));
        }
    }

    // --command: run each registered extension command after ready, before the
    // scenario. Unknown command or handler error logs ok:false + error and
    // continues (does not abort the run). TUI mode runs them on a task after
    // the TUI loop is up: a command that opens a dialog would otherwise
    // block its own response (the dialog is answered in the TUI).
    let mut rpc_quit: Option<i32> = None;
    if tui_mode {
        let c_rt = rt.clone();
        let c_log = log.clone();
        let c_commands = commands.clone();
        tokio::spawn(async move {
            for (name, cargs) in &c_commands {
                // WP-1207: the runtime routes the command to its owning peer.
                let resp = c_rt
                    .request("command", json!({"name":name,"args":cargs}))
                    .await;
                let (ok, error) = match resp {
                    Decision::Response(r) if r.get("success") == Some(&json!(true)) => (true, None),
                    Decision::Response(r) => (
                        false,
                        r.get("error").and_then(Value::as_str).map(str::to_string),
                    ),
                    Decision::Unavailable => {
                        (false, Some("command unanswered: bridge not running".into()))
                    }
                };
                let mut line = json!({"kind":"command","name":name,"ok":ok});
                if let Some(e) = error {
                    line["error"] = json!(e);
                }
                c_log.emit(line);
            }
        });
    } else {
        for (name, cargs) in &commands {
            let resp = rt
                .request("command", json!({"name":name,"args":cargs}))
                .await;
            let (ok, error) = match resp {
                Decision::Response(r) if r.get("success") == Some(&json!(true)) => (true, None),
                Decision::Response(r) => (
                    false,
                    r.get("error").and_then(Value::as_str).map(str::to_string),
                ),
                Decision::Unavailable => {
                    (false, Some("command unanswered: bridge not running".into()))
                }
            };
            let mut line = json!({"kind":"command","name":name,"ok":ok});
            if let Some(e) = error {
                line["error"] = json!(e);
            }
            log.emit(line);
        }
    }

    // Interactive mode: the TUI owns input and lifetime; the agent loop runs
    // until the user quits (Item::End). Non-interactive: seed the scripted
    // runs and end immediately.
    if tui_mode {
        // E5S18 (P0-1): the first-run flow — a fresh DEFAULT agent dir
        // starts with the theme/model wizard instead of silently echoing
        // fake. A raw-mode terminal loop runs BEFORE the TUI takes over
        // the screen; a terminal error degrades to the normal start
        // (the non-interactive path already guards the headless case).
        let mut first_run: Option<crate::first_run::FirstRunOutcome> = None;
        if !explicit_agent_dir && crate::first_run::is_fresh_default_install(&agent_dir, true) {
            match crate::first_run::run(&agent_dir) {
                Ok(o) => first_run = o,
                Err(e) => eprintln!("[first-run] {e}"),
            }
        }
        // The flow's theme choice becomes the starting theme (the fresh
        // config has no theme; the WP-607 block below consumes it).
        if let Some(fr) = &first_run {
            if agent_config.theme.is_none() {
                agent_config.theme = Some(fr.theme.clone());
            }
            // The explicit fake choice is marked unmistakably (P0-1
            // acceptance): `fake/fake (test model)` in the status bar.
            if fr.fake_chosen {
                model_label = "fake/fake (test model)".to_string();
            }
        }
        // WP-606: upstream keybinding schema + <agentDir>/keybindings.json.
        // An invalid file is logged (with the valid actions) and the TUI
        // starts on the defaults with the error in the status bar.
        // WP-608: the slash menu gets the extension commands and the
        // discovered prompt templates (WP-307). WP-1210 gap fix: the
        // extension commands come from the runtime's architecture-order
        // aggregation (core extensions first, then the sidecar, then user
        // peers) instead of the sidecar's `ready` payload alone — a core
        // extension's registered commands appear in the `/` menu the same
        // way a peer's do, and their dispatch goes through `rt.request`
        // (core-first, in-process).
        let ext_cmds: Vec<crate::tui::commands::Command> = rt
            .commands()
            .into_iter()
            .map(|(name, description)| crate::tui::commands::Command {
                name,
                description: description.unwrap_or_default(),
                argument_hint: None,
                source: crate::tui::commands::Source::Extension,
            })
            .collect();
        let tui_templates = crate::templates::discover_with(
            &agent_dir,
            &cwd,
            project_trusted,
            no_prompt_templates,
            &template_paths,
        );
        let mut app = crate::tui::TuiApp::with_kb(
            kb,
            model_label,
            cwd.display().to_string(),
            session.id.lock().unwrap().clone(),
        )
        .with_shortcuts(ext_shortcuts)
        .with_commands(ext_cmds, tui_templates)
        .with_skills(skills)
        .with_extra_models(extra_models);
        // E5S10: the /settings menu edits the v0 settings surface (the
        // E5S21 set) — the fields snapshot the loaded config; saving
        // writes the merge back to settings.json.
        app.settings_fields = crate::tui::settings_menu::fields_from_config(&agent_config);
        if let Some(e) = kb_error {
            app.last_error = Some(format!("keybindings: {e}"));
        }
        // WP-607 + E5S12 slice B: the starting theme — `--use-theme`
        // wins over the `theme` setting for this run (upstream
        // applyOverrides); `--no-themes` skips the setting (the explicit
        // `--theme` paths still resolve — upstream). An invalid name
        // keeps the built-in dark theme and reports in the status bar.
        let theme_setting = if no_themes {
            use_theme_flag.clone()
        } else {
            use_theme_flag
                .clone()
                .or_else(|| agent_config.theme.clone())
        };
        if let Some(setting) = theme_setting.as_deref() {
            if let Some(name) = crate::tui::theme::resolve_theme_setting(Some(setting)) {
                // The explicit `--theme` paths first (the CLI scope wins),
                // then the built-ins + the agent dir.
                let loaded = extra_themes
                    .get(&name)
                    .and_then(|f| std::fs::read_to_string(f).ok())
                    .and_then(|c| crate::tui::theme::Theme::from_json(&name, &c).ok())
                    .or_else(|| crate::tui::theme::Theme::load(&agent_dir, &name).ok());
                match loaded {
                    Some(t) => {
                        app.theme = t;
                    }
                    None => {
                        let e = crate::tui::theme::Theme::load(&agent_dir, &name)
                            .err()
                            .unwrap_or_else(|| format!("theme not found: {name:?}"));
                        crate::corelog::line(&format!("[core] theme: {e}"));
                        app.last_error = Some(format!("theme: {e}"));
                    }
                }
            }
        }
        let submit_tx = msg_tx.clone();
        // E5S5 bug round 2: the submit closure marks the run active at
        // acceptance (same gate as the RPC `prompt` handler).
        let submit_run_active = ctx.run_active.clone();
        // E5S5 slice 1: the /compact sender (the agent loop consumes the
        // Item::Compact off the same channel as user turns).
        let compact_tx = msg_tx.clone();
        let end_tx = msg_tx.clone();
        // E5S12 (upstream initialMessages): positional messages seed the
        // TUI as queued initial turns — the same runs print mode executes
        // headless (the TUI renders the turn events as they stream).
        for r in &runs {
            let _ = msg_tx.send(Item::User(QueuedUser {
                text: r.text.clone(),
                source: "cli",
                steps: vec![],
                images: r.images.clone(),
                compact_summary: r.compact_summary.clone(),
                custom_trigger: None,
            }));
        }
        // E5S21: the `hideThinkingBlock` setting starts the TUI with all
        // thinking blocks collapsed (upstream default false).
        if agent_config.hide_thinking_block == Some(true) {
            app.hide_thinking = true;
        }
        // WP-1102 (D6): the upstream renderProjectTrustWarningIfNeeded —
        // one transcript line when the run resolved untrusted AND
        // trust-requiring resources exist.
        if !project_trusted && crate::trust::has_trust_requiring_resources(&cwd) {
            app.transcript.push(crate::tui::Msg {
                role: "system",
                text: "Project is not trusted: .pi settings/mcp/skills are ignored. Use /trust to change this.".into(),
            });
        }
        let dialog_rt = rt.clone();
        let dialog_log = log.clone();
        let result = crate::tui::terminal::run(
            &mut app,
            log.subscribe(),
            ui_rx,
            move |text| {
                // E5S5 bug round 2: set at acceptance (the user's Enter)
                // so the session-swap guard sees the turn before it
                // starts; agent_task clears the flag when it settles.
                submit_run_active.store(true, std::sync::atomic::Ordering::SeqCst);
                if submit_tx.send(Item::User(QueuedUser {
                    text: text.to_string(),
                    source: "tui",
                    steps: vec![],
                    images: vec![],
                    compact_summary: crate::model::DEFAULT_COMPACT_SUMMARY.to_string(),
                    custom_trigger: None,
                })).is_err()
                {
                    // The agent loop is gone: the turn will never run —
                    // don't leave the swap gate stuck.
                    submit_run_active.store(false, std::sync::atomic::Ordering::SeqCst);
                }
            },
            move |outcome| match outcome {
                // WP-604: the answer flows back over the unchanged bridge
                // protocol; the event log records the round trip.
                crate::tui::dialog::DialogOutcome::Answered {
                    id,
                    method,
                    title,
                    message,
                    response,
                } => {
                    // WP-1207: the answer goes back to the dialog's origin
                    // peer (the runtime's route table — the TUI does not
                    // know or care which peer asked).
                    dialog_rt.send_ui_response(&id, response.clone());
                    dialog_log.emit(
                        json!({"kind":"extension_ui_request","id":id,"method":method,
                        "title":title,"message":message,"response":response}),
                    );
                }
                // Timeout: the sidecar already resolved with its upstream
                // default — the TUI only stops showing the dialog.
                crate::tui::dialog::DialogOutcome::TimedOut {
                    id,
                    method,
                    title,
                    message,
                } => {
                    dialog_log.emit(
                        json!({"kind":"extension_ui_request","id":id,"method":method,
                        "title":title,"message":message,"response":Value::Null,"timedOut":true}),
                    );
                }
            },
            agent_dir.clone(),
            crate::config::normalized_session_dir(session_dir.as_deref()),
            {
                let req_rt = rt.clone();
                let req_log = log.clone();
                move |label, extra, ty, payload| {
                    // WP-608: the slash command's bridge round-trip; the
                    // result comes back as a TUI-only event rendered in the
                    // transcript.
                    let ty = ty.to_string();
                    let c = req_rt.clone();
                    let l = req_log.clone();
                    tokio::spawn(async move {
                        let resp = c.request(&ty, payload).await;
                        let (ok, text) = match resp {
                            Decision::Response(r) if r.get("success") == Some(&json!(true)) => {
                                let data = r.get("data").cloned().unwrap_or(Value::Null);
                                let text = if data == json!({ "ok": true }) {
                                    String::new()
                                } else {
                                    data.as_str()
                                        .map(str::to_string)
                                        .unwrap_or_else(|| data.to_string())
                                };
                                (true, text)
                            }
                            Decision::Response(r) => (
                                false,
                                r.get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("failed")
                                    .to_string(),
                            ),
                            Decision::Unavailable => (false, "bridge not running".into()),
                        };
                        let mut ev = json!({
                            "kind": "bridge_cmd_result",
                            "label": label,
                            "ok": ok,
                            "text": text,
                        });
                        if ok {
                            if let Some(obj) = extra.as_object() {
                                for (k, v) in obj {
                                    ev[k] = v.clone();
                                }
                            }
                        }
                        l.emit_tui(ev);
                    });
                }
            },
            {
                let resume_session = session.clone();
                let resume_ctx = ctx.clone();
                move |path: &str| -> Result<(
                    String,
                    Option<String>,
                    Vec<serde_json::Value>,
                ), String> {
                    // WP-609: resume the selected file in place (the core
                    // keeps the same Arc<Session>; the identity/file
                    // swap is inside Session::resume_from) and snapshot
                    // id + transcript for the TUI display.
                    resume_session
                        .resume_from(std::path::Path::new(path))
                        .map_err(|e| e.to_string())?;
                    // WP-1216 bug fix 2: an in-process session switch is
                    // a session start — the previous session's
                    // `set_active_tools` override (e.g. a plan-mode
                    // filter, or a faulted extension's set left in
                    // flight) does not leak into the resumed session.
                    crate::agent::reset_active_tools(&resume_ctx);
                    // E5S5 slice 2: reset the cumulative usage/cost (the
                    // bar + final usage event are per-session) and emit
                    // the zeroed bar update.
                    *resume_ctx.usage_total.lock().unwrap() = crate::model::Usage::default();
                    *resume_ctx.cost_total.lock().unwrap() = 0.0;
                    crate::agent::emit_usage_event(&resume_ctx);
                    let id = resume_session.id.lock().unwrap().clone();
                    let name = resume_session.name();
                    let msgs = crate::agent::session_display_msgs(&resume_session);
                    Ok((id, name, msgs))
                }
            },
            move || {
                let _ = end_tx.send(Item::End);
            },
            {
                let pane_rt = rt.clone();
                move |key: serde_json::Value| {
                    // WP-1006: fire-and-forget — the pane's component
                    // decides the close via pane_close. WP-1207: routed to
                    // the pane's origin peer.
                    pane_rt.send_pane_key(key);
                }
            },
            move |instructions: Option<String>| {
                let _ = compact_tx.send(crate::agent::Item::Compact(instructions, None));
            },
            {
                // E5S5 slice 2: the session lifecycle bundle (upstream
                // runtime-host operations on the core's session handle).
                let c_new = ctx.clone();
                let c_name = ctx.clone();
                let c_clone = ctx.clone();
                let c_forkm = ctx.clone();
                let c_fork = ctx.clone();
                let c_tree = ctx.clone();
                let c_nav = ctx.clone();
                let c_info = ctx.clone();
                let c_export = ctx.clone();
                let c_import = ctx.clone();
                let c_share = ctx.clone();
                let c_bug = ctx.clone();
                let c_mcp = ctx.mcp.clone();
                // E5S10: /reload — re-read keybindings, settings, skills,
                // prompts and themes from the agent dir (upstream
                // semantics; the closure owns the discovery inputs). A
                // settings/keybindings load error fails the reload (the
                // TUI keeps the old state and reports); a theme load error
                // keeps the old theme and reports alongside.
                let r_agent_dir = agent_dir.clone();
                let r_cwd = cwd.clone();
                let r_trusted = project_trusted;
                let r_no_skills = no_skills;
                let r_skill_flag = skills_flag.clone();
                let r_no_templates = no_prompt_templates;
                let r_template_paths = template_paths.clone();
                let r_extra_themes = extra_themes.clone();
                crate::tui::SessionCmds {
                    new: Box::new(move || crate::agent::session_new_apply(&c_new)),
                    name: Box::new(move |args: &str| -> (String, Option<String>) {
                        if args.trim().is_empty() {
                            // Upstream: bare /name shows the current name
                            // (or the usage line when none is set).
                            match c_name.session.name().filter(|n| !n.is_empty()) {
                                Some(n) => (format!("Session name: {n}"), c_name.session.name()),
                                None => ("Usage: /name <name>".to_string(), None),
                            }
                        } else {
                            match crate::agent::session_set_name_apply(&c_name, args) {
                                Ok(stored) => {
                                    let line = if stored == args.trim() {
                                        format!("Session name set: {stored}")
                                    } else {
                                        // Upstream warns about the
                                        // appendSessionInfo normalization.
                                        format!(
                                            "Session name set: {stored} (normalized from \"{args}\")"
                                        )
                                    };
                                    (line, Some(stored))
                                }
                                Err(e) => (format!("✗ {e}"), c_name.session.name()),
                            }
                        }
                    }),
                    clone: Box::new(move || {
                        let id = crate::agent::session_clone_apply(&c_clone)?;
                        Ok((id, crate::agent::session_display_msgs(&c_clone.session)))
                    }),
                    fork_messages: Box::new(move || {
                        crate::agent::session_fork_messages(&c_forkm)
                            .into_iter()
                            .map(|m| {
                                let id = m["entryId"].as_str().unwrap_or_default().to_string();
                                let text = m["text"].as_str().unwrap_or_default();
                                let mut short: String = text.chars().take(80).collect();
                                if text.chars().count() > 80 {
                                    short.push('…');
                                }
                                (id, short)
                            })
                            .collect()
                    }),
                    fork: Box::new(move |entry_id: String| {
                        crate::agent::session_fork_apply(&c_fork, &entry_id)
                    }),
                    tree: Box::new(move || {
                        let tree = c_tree.session.tree();
                        let leaf = c_tree.session.leaf_id();
                        crate::session::tree_rows_marked(&tree, leaf.as_deref())
                    }),
                    navigate: Box::new(move |entry_id: String| {
                        crate::agent::session_navigate_apply(&c_nav, &entry_id)
                    }),
                    session_info: Box::new(move || crate::agent::session_info_text(&c_info)),
                    export: Box::new(move |path: Option<String>| {
                        // Upstream handleExportCommand: the `.jsonl`
                        // argument picks the JSONL export, everything else
                        // (including the no-argument case) is HTML.
                        let format = if path
                            .as_deref()
                            .is_some_and(|p| p.ends_with(".jsonl"))
                        {
                            "jsonl"
                        } else {
                            "html"
                        };
                        let p = crate::agent::session_export_apply(&c_export, format, path)?;
                        Ok(format!("Session exported to: {}", p.display()))
                    }),
                    import: Box::new(move |path: String| {
                        crate::agent::session_import_apply(&c_import, &path)
                    }),
                    share: Box::new(move || {
                        let (dir, note) = crate::agent::session_share_apply(&c_share)?;
                        Ok(format!(
                            "Share artifacts: {}/session.jsonl, {}/session.html\n{note}",
                            dir.display(),
                            dir.display()
                        ))
                    }),
                    bug: Box::new(move |hint: Option<String>| {
                        let (path, _id) = crate::agent::session_bug_report_apply(&c_bug, hint)?;
                        Ok(format!(
                            "Bug report written to: {}\n(v0: no upload — paste the report into an issue)",
                            path.display()
                        ))
                    }),
                    mcp_status: Box::new(move || c_mcp.status_lines().join("\n")),
                    reload: Box::new(move || {
                        let cfg = crate::config::load(&r_agent_dir)
                            .map_err(|e| format!("settings: {e}"))?;
                        // Same lenient rule as the startup merge: an invalid
                        // project settings file is logged, the unmerged
                        // config stands.
                        let cfg = match crate::config::merge_project_settings(
                            cfg.clone(),
                            &r_cwd,
                            r_trusted,
                        ) {
                            Ok(c) => c,
                            Err(e) => {
                                crate::corelog::line(&format!(
                                    "[core] project settings rejected: {e}"
                                ));
                                cfg
                            }
                        };
                        let kb = crate::tui::keybindings::KeybindingManager::load(&r_agent_dir)
                            .map_err(|e| format!("keybindings: {e}"))?;
                        let (theme, theme_error) =
                            match crate::tui::theme::resolve_theme_setting(cfg.theme.as_deref()) {
                                Some(name) => {
                                    let loaded = r_extra_themes
                                        .get(&name)
                                        .and_then(|f| std::fs::read_to_string(f).ok())
                                        .and_then(|c| {
                                            crate::tui::theme::Theme::from_json(&name, &c).ok()
                                        })
                                        .or_else(|| {
                                            crate::tui::theme::Theme::load(&r_agent_dir, &name).ok()
                                        });
                                    match loaded {
                                        Some(t) => (Some(t), None),
                                        None => (None, Some(format!("theme not found: {name:?}"))),
                                    }
                                }
                                None => (None, None),
                            };
                        let mut warns = Vec::new();
                        let mut r_skills = if r_no_skills {
                            Vec::new()
                        } else {
                            crate::skills::load(&r_agent_dir, &r_cwd, r_trusted, &mut warns)
                        };
                        if !r_skill_flag.is_empty() {
                            let mut names: std::collections::HashSet<String> =
                                r_skills.iter().map(|s| s.name.clone()).collect();
                            for p in resolve_resource_paths(&r_cwd, &r_skill_flag) {
                                for s in crate::skills::load_explicit(&p, &mut warns) {
                                    if names.insert(s.name.clone()) {
                                        r_skills.push(s);
                                    }
                                }
                            }
                        }
                        let templates = crate::templates::discover_with(
                            &r_agent_dir,
                            &r_cwd,
                            r_trusted,
                            r_no_templates,
                            &r_template_paths,
                        );
                        let (skill_count, template_count) = (r_skills.len(), templates.len());
                        Ok(crate::tui::ReloadOutcome {
                            kb,
                            // Removed setting → the upstream default (the
                            // startup rule: unset hideThinkingBlock = false).
                            hide_thinking: Some(cfg.hide_thinking_block.unwrap_or(false)),
                            theme,
                            theme_error,
                            skills: r_skills,
                            templates,
                            summary: format!(
                                "Reloaded keybindings, settings, skills ({}), prompts ({}), themes",
                                skill_count, template_count
                            ),
                        })
                    }),
                }
            },
        )
        .await;
        if let Err(e) = result {
            crate::corelog::line(&format!("[core] tui: {e}"));
        }
    } else if ctx.out_mode == crate::agent::OutputMode::Rpc {
        // WP-802: the stdin command loop owns the input; runs are queued
        // per `prompt` (upstream: the process idles on open stdin).
        let code = rpc_command_loop(ctx.clone()).await;
        let _ = msg_tx.send(Item::End);
        let _ = tokio::time::timeout(Duration::from_secs(10), done_rx).await;
        rpc_quit = Some(code);
    } else {
        // Seed the runs: one agent run per user message. Fake mode validates each
        // model_script up front; provider mode ignores scripts (real completions).
        for r in &runs {
            if fake_mode {
                FakeDriver::from_steps(&r.steps, &r.compact_summary)
                    .with_context(|| "parsing model_script")?;
            }
            let source: &'static str = if r.steps.is_empty() && scenario_path.is_none() {
                "cli"
            } else {
                "rpc"
            };
            msg_tx
                .send(Item::User(QueuedUser {
                    text: r.text.clone(),
                    source,
                    steps: r.steps.clone(),
                    images: r.images.clone(),
                    compact_summary: r.compact_summary.clone(),
                    custom_trigger: None,
                }))
                .unwrap();
        }
        msg_tx.send(Item::End).unwrap();
        // Wait for the scenario (and any extension-injected user messages).
        let _ = done_rx.await;
    }

    // Clean shutdown: session_shutdown → sidecar exits 0. The core marks the
    // state Stopped once the shutdown is sent (avoids misclassifying the
    // normal-exit race); a non-zero sidecar exit is still recorded as a
    // failure. A bridge that never reached `Running` (sidecar degraded
    // mid-run, or spawn/handshake failed — WP-1401) has no live sidecar to
    // shut down: skip the handshake; a degraded bridge exits 3 below, a
    // spawn failure exits 0 (the run used built-ins only, never touched
    // the bridge).
    // E3S3: the core's MCP connections close first (the actors end their
    // transports: stdio stdin close + kill-on-drop, HTTP best-effort
    // DELETE) — independent of the bridge state.
    ctx.mcp.close().await;
    // WP-1207: clean shutdown of ALL peers. The sidecar's exit-code
    // semantics are unchanged (degraded sidecar -> the run fails); a user
    // peer's exit never changes the run's code (crash isolation). `fail`
    // records the sidecar's non-zero shutdown exit, as before.
    rt.shutdown(&ctx.fail).await;

    // WP-802: rpc quit is its own exit code (EOF -> 0, SIGTERM -> 143);
    // in-band run errors never change the quit code.
    if let Some(code) = rpc_quit {
        std::process::exit(code);
    }

    // Final event: the full session (acked: written+flushed before exit).
    // WP-610: print/json keep stdout clean — no usage/transcript events.
    if !bench && ctx.out_mode == crate::agent::OutputMode::Ndjson {
        if print_usage {
            let u = *ctx.usage_total.lock().unwrap();
            let cost = *ctx.cost_total.lock().unwrap();
            log.emit(json!({"kind":"usage","input":u.input,"output":u.output,
                "cacheRead":u.cache_read,"cacheWrite":u.cache_write,"costUsd":cost}));
        }
        log.emit_final(json!({"kind":"transcript","session":session.dump()}))
            .await;
    } else if ctx.out_mode == crate::agent::OutputMode::Text {
        // Upstream print mode: the final assistant text, one trailing newline.
        if let Some(t) = ctx.text_final.lock().unwrap().take() {
            use std::io::Write;
            let mut out = std::io::stdout();
            let _ = writeln!(out, "{t}");
            let _ = out.flush();
        }
    }

    // Json/Rpc stdout drain: the writer task may still hold queued lines
    // (lost when the process exits and the runtime aborts it). The sentinel
    // acks only after every earlier line is written+flushed.
    if matches!(
        ctx.out_mode,
        crate::agent::OutputMode::Json | crate::agent::OutputMode::Rpc
    ) {
        if let Some(tx) = &ctx.json_tx {
            let (atx, arx) = tokio::sync::oneshot::channel();
            if tx.send((String::new(), Some(atx))).is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(5), arx).await;
            }
        }
    }

    // 0 = clean; 2 = scenario/model-script or shutdown failure; 3 = degraded
    // (sidecar crashed mid-run — protocol: degraded is terminal, no respawn).
    // WP-610: print/json use the upstream exit codes (1 for any failure).
    Ok(match ctx.out_mode {
        crate::agent::OutputMode::Ndjson => {
            if rt.sidecar_degraded_seen() {
                3
            } else if fail.lock().unwrap().is_some() {
                2
            } else {
                0
            }
        }
        _ => {
            if rt.sidecar_degraded_seen() || fail.lock().unwrap().is_some() {
                1
            } else {
                0
            }
        }
    })
}

/// WP-802: the `--mode rpc` stdin command loop (upstream rpc-mode.ts
/// surface). WP10/E5S3: the FULL upstream command surface (the 33 commands
/// of rpc-commands.md v1.6.0 — see [`RPC_COMMANDS`]); responses and session
/// events share stdout (events through the json writer, responses here).
/// stdin EOF -> 0, SIGTERM (unix) / ctrl+c (windows) -> 143.
async fn rpc_command_loop(ctx: Arc<crate::agent::Core>) -> i32 {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    // WP-1008: tokio::signal::unix is not available on windows — the
    // console ctrl+c is the platform equivalent of the SIGTERM kill.
    // E5S3 bug round: the termination future is created ONCE and pinned
    // across the whole loop — while an async handler is pending (bash runs
    // inline with no timeout; compact/clear_queue await the agent loop),
    // term_fut must stay polled. Otherwise tokio captures the signal and
    // the process is unkillable (clients must SIGKILL) until the handler
    // resolves.
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    #[cfg(unix)]
    let term_fut = sigterm.recv();
    #[cfg(not(unix))]
    let term_fut = tokio::signal::ctrl_c();
    tokio::pin!(term_fut);
    let mut exit_code = 0i32;
    loop {
        tokio::select! {
            _ = &mut term_fut => {
                exit_code = 143;
                break;
            }
            line = lines.next_line() => match line {
                Ok(Some(l)) => {
                    // The handler runs with term_fut still live: a hanging
                    // command must not pin the process against SIGTERM /
                    // ctrl+c. The termination wins and the pending handler
                    // is abandoned (no response for it is sent).
                    tokio::select! {
                        _ = &mut term_fut => {
                            exit_code = 143;
                            break;
                        }
                        _ = handle_rpc_line(&ctx, &l) => {}
                    }
                }
                Ok(None) => break, // EOF: the client closed stdin
                Err(_) => break,
            },
        }
    }
    let _ = Ordering::SeqCst; // (flag reads happen in handle_rpc_line)
    exit_code
}

/// WP-905: resident set size in MiB (Linux: /proc/self/status VmRSS;
/// other platforms: 0 — the CI bench job runs on Linux).
fn bench_rss_mb() -> f64 {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return 0.0;
    };
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|l| l.trim().trim_end_matches(" kB").parse::<f64>().ok())
        .map(|kb| (kb / 1024.0 * 10.0).round() / 10.0)
        .unwrap_or(0.0)
}

/// WP10/E5S3: the binding command list — every command documented in the
/// pinned `upstream/packages/coding-agent/docs/rpc-commands.md` (v1.6.0),
/// in doc order. The e2e drives this full list; no entry may answer
/// `Unknown command`. (The pi-rust-only additions — `export_jsonl`,
/// `import_session`, `share_session`, `bug_report` — are handled below but
/// are not upstream commands.) Test fixture: the wire-level guarantee (no
/// `Unknown command` for any entry) is the e2e in tests/rpc.rs, which
/// carries its own copy of the list.
#[cfg(test)]
const RPC_COMMANDS: [&str; 33] = [
    "prompt",
    "steer",
    "follow_up",
    "abort",
    "clear_queue",
    "new_session",
    "get_state",
    "get_messages",
    "set_model",
    "cycle_model",
    "get_available_models",
    "set_thinking_level",
    "cycle_thinking_level",
    "get_available_thinking_levels",
    "set_steering_mode",
    "set_follow_up_mode",
    "compact",
    "set_auto_compaction",
    "set_auto_retry",
    "abort_retry",
    "bash",
    "abort_bash",
    "get_session_stats",
    "export_html",
    "switch_session",
    "fork",
    "clone",
    "get_fork_messages",
    "get_entries",
    "get_tree",
    "get_last_assistant_text",
    "set_session_name",
    "get_commands",
];

/// WP10/E5S3: the upstream `EXTENDED_THINKING_LEVELS` order (pi-ai
/// models.ts) — the clamp/cycle base.
const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The active model as (provider, id) — both None only before a model is
/// selected (v0 always starts with one).
fn rpc_active_model(ctx: &crate::agent::Core) -> (Option<String>, Option<String>) {
    let m = ctx.model.lock().unwrap().0.clone();
    (
        m.get("provider")
            .and_then(Value::as_str)
            .map(str::to_string),
        m.get("id").and_then(Value::as_str).map(str::to_string),
    )
}

/// The active thinking level as displayed (`off` when never set — the
/// driver sends nothing at None, so "off" is the effective level).
fn rpc_active_thinking_level(ctx: &crate::agent::Core) -> String {
    ctx.model
        .lock()
        .unwrap()
        .1
        .clone()
        .unwrap_or_else(|| "off".to_string())
}

/// WP10/E5S3: the full Model object for a provider/id — the registry
/// definition (camelCase serde, the upstream Model object shape) when the
/// model is catalogued; else the minimal `{id, provider}` (extension-
/// registered models have no catalog entry — documented v0 limit).
fn rpc_model_json(ctx: &crate::agent::Core, provider: &str, model_id: &str) -> Value {
    match ctx.registry().resolve(provider, model_id) {
        Some(m) => serde_json::to_value(m).unwrap_or(Value::Null),
        None => json!({"id": model_id, "provider": provider}),
    }
}

/// WP10/E5S3: the active model's thinking levels — the port of upstream
/// `getSupportedThinkingLevels` (pi-ai models.ts): no resolvable model →
/// the full option list; `!reasoning` → `["off"]`; a reasoning model
/// exposes the five base levels, plus `xhigh`/`max` only when
/// `thinkingLevelMap` maps them (an explicit `null` excludes any level).
fn rpc_thinking_levels(ctx: &crate::agent::Core) -> Vec<String> {
    let full = || {
        THINKING_LEVELS
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    };
    let (p, id) = rpc_active_model(ctx);
    let Some(m) = p.zip(id).and_then(|(p, i)| ctx.registry().resolve(&p, &i)) else {
        return full();
    };
    if !m.reasoning {
        return vec!["off".to_string()];
    }
    let map = m.thinking_level_map.as_ref();
    THINKING_LEVELS
        .iter()
        .copied()
        .filter(|l| match map.and_then(|map| map.get(*l)) {
            Some(v) if v.is_null() => false,
            None => !matches!(*l, "xhigh" | "max"),
            Some(_) => true,
        })
        .map(|s| s.to_string())
        .collect()
}

/// WP10/E5S3: the port of upstream `clampThinkingLevel` (pi-ai models.ts)
/// — `setThinkingLevel` clamps to the model's levels instead of failing:
/// the first available level at/above the request, else at/below, else the
/// first available.
fn rpc_clamp_thinking_level(level: &str, available: &[String]) -> String {
    let first = || {
        available
            .first()
            .cloned()
            .unwrap_or_else(|| "off".to_string())
    };
    if let Some(i) = available.iter().position(|l| l == level) {
        return available[i].clone();
    }
    let Some(req) = THINKING_LEVELS.iter().copied().position(|l| l == level) else {
        return first();
    };
    for cand in THINKING_LEVELS[req..].iter().copied() {
        if let Some(i) = available.iter().position(|l| *l == cand) {
            return available[i].clone();
        }
    }
    for cand in THINKING_LEVELS[..req].iter().copied().rev() {
        if let Some(i) = available.iter().position(|l| *l == cand) {
            return available[i].clone();
        }
    }
    first()
}

/// WP10/E5S3: the `get_commands` sourceInfo scope — a resource under the
/// cwd is project-scoped, else user-scoped (best-effort: the bridge
/// command registry carries no path/scope — upstream `SourceInfo` fields
/// the v0 discovery does not track).
fn rpc_source_scope(path: &std::path::Path, cwd: &std::path::Path) -> &'static str {
    if path.starts_with(cwd) {
        "project"
    } else {
        "user"
    }
}

/// WP10/E5S3: async — `compact` and `clear_queue` queue their work through
/// the agent loop and await the outcome (the loop is the single command
/// processor; the run itself proceeds on the agent task).
async fn handle_rpc_line(ctx: &Arc<crate::agent::Core>, line: &str) {
    use std::sync::atomic::Ordering;
    let v: Value = match serde_json::from_str(line.trim()) {
        Ok(v) => v,
        Err(e) => {
            if let Some(tx) = &ctx.json_tx {
                let _ = tx.send((
                    json!({"id":Value::Null,"type":"response","command":Value::Null,
                        "success":false,"error":format!("Failed to parse command: {e}")})
                    .to_string(),
                    None,
                ));
            }
            return;
        }
    };
    let id = v.get("id").cloned().unwrap_or(Value::Null);
    let command = v
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let respond = |success: bool, data: Option<Value>, error: Option<String>| {
        let mut resp =
            json!({"id":id.clone(),"type":"response","command":command.clone(),"success":success});
        if let Some(d) = data {
            resp["data"] = d;
        }
        if let Some(e) = error {
            resp["error"] = json!(e);
        }
        if let Some(tx) = &ctx.json_tx {
            let _ = tx.send((resp.to_string(), None));
        }
    };
    match command.as_str() {
        "prompt" => {
            let message = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if v.get("images").is_some() {
                crate::corelog::line("[core] rpc: `images` is accepted but unmapped in v0");
            }
            if ctx.run_active.load(Ordering::SeqCst) {
                match v.get("streamingBehavior").and_then(Value::as_str) {
                    Some("steer" | "followUp") => {
                        // v0 deviation: queued as a follow-up run, not a
                        // mid-turn steer (the run loop is sequential).
                        respond(true, Some(json!({"disposition":"queued"})), None);
                        let _ = ctx.msg_tx.send(crate::agent::Item::User(crate::agent::QueuedUser {
                            text: message, source: "rpc", steps: Vec::new(), images: Vec::new(), compact_summary: crate::model::DEFAULT_COMPACT_SUMMARY.to_string(), custom_trigger: None,
                        }));
                    }
                    _ => respond(false, None, Some(
                        "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
                            .to_string(),
                    )),
                }
            } else {
                // E5S5 bug round 2: the flag is set at ACCEPTANCE — before
                // the client is told "started" — so a swap sent back-to-back
                // (the same RPC loop thread, serialized after this handler)
                // is rejected by session_swap_blocked instead of racing the
                // run's start. agent_task re-stores true (a no-op here) and
                // clears the flag when the run settles.
                ctx.run_active.store(true, Ordering::SeqCst);
                // E5S5 fix round (response order): the agent loop `take()`s
                // its ctx.done oneshot exactly once, on exit — None means it
                // already died (a prior run broke it), so refuse BEFORE
                // promising "started".
                if ctx.done.lock().unwrap().is_none() {
                    ctx.run_active.store(false, Ordering::SeqCst);
                    crate::corelog::line("[core] rpc: prompt refused — agent loop not running");
                    respond(false, None, Some("Agent is not running".to_string()));
                } else {
                    // Upstream order (regression fix for 196ebfd's
                    // send-before-respond): the response lands before the
                    // run's events — the queue send happens only after the
                    // client has seen "started".
                    respond(true, Some(json!({"disposition":"started"})), None);
                    let sent =
                        ctx.msg_tx
                            .send(crate::agent::Item::User(crate::agent::QueuedUser {
                                text: message,
                                source: "rpc",
                                steps: Vec::new(),
                                images: Vec::new(),
                                compact_summary: crate::model::DEFAULT_COMPACT_SUMMARY.to_string(),
                                custom_trigger: None,
                            }));
                    if sent.is_err() {
                        // The loop died in the microsecond between the
                        // liveness check and the send: the client already
                        // saw "started", so this corrective typed error is
                        // the honest tail of the exchange. Clear the flag
                        // so the session-swap gate is not stuck.
                        ctx.run_active.store(false, Ordering::SeqCst);
                        crate::corelog::line("[core] rpc: prompt dropped — agent loop not running");
                        respond(false, None, Some("Agent is not running".to_string()));
                    }
                }
            }
        }
        // E5S5 slice 2: the session commands (upstream RPC names/shape;
        // v0: the extension cancellation events (session_before_switch /
        // session_before_fork) are not wired — cancelled is always false).
        "new_session" => {
            if v.get("parentSession").is_some() {
                crate::corelog::line(
                    "[core] rpc: `new_session.parentSession` is accepted but ignored in v0",
                );
            }
            match crate::agent::session_new_apply(ctx) {
                Ok(id) => {
                    crate::corelog::line(&format!("[core] rpc: new session {id}"));
                    respond(true, Some(json!({"cancelled": false})), None)
                }
                Err(e) => respond(false, None, Some(e)),
            }
        }
        "set_session_name" => match v.get("name").and_then(Value::as_str) {
            Some(name) => match crate::agent::session_set_name_apply(ctx, name) {
                Ok(stored) => {
                    crate::corelog::line(&format!("[core] rpc: session name {stored:?}"));
                    respond(true, None, None)
                }
                Err(e) => respond(false, None, Some(e)),
            },
            None => respond(false, None, Some("Session name cannot be empty".into())),
        },
        "fork" => match v.get("entryId").and_then(Value::as_str) {
            Some(entry_id) => match crate::agent::session_fork_apply(ctx, entry_id) {
                Ok((id, text, _msgs)) => {
                    crate::corelog::line(&format!("[core] rpc: forked into session {id}"));
                    respond(true, Some(json!({"text": text, "cancelled": false})), None)
                }
                Err(e) => respond(false, None, Some(e)),
            },
            None => respond(false, None, Some("Invalid entry ID for forking".into())),
        },
        "clone" => match crate::agent::session_clone_apply(ctx) {
            Ok(id) => {
                crate::corelog::line(&format!("[core] rpc: cloned into session {id}"));
                respond(true, Some(json!({"cancelled": false})), None)
            }
            Err(e) => respond(false, None, Some(e)),
        },
        "get_tree" => respond(
            true,
            Some(json!({"tree": ctx.session.tree(), "leafId": ctx.session.leaf_id()})),
            None,
        ),
        "get_fork_messages" => respond(
            true,
            Some(json!({"messages": crate::agent::session_fork_messages(ctx)})),
            None,
        ),
        "get_session_stats" => respond(true, Some(crate::agent::session_stats_json(ctx)), None),
        // E5S5 slice 3: session I/O. `export_html` is the upstream RPC
        // command (rpc-mode.ts:619 — `outputPath` → `{path}`); `export_jsonl`
        // is the pi-rust addition for the TUI /export `.jsonl` path.
        "export_html" | "export_jsonl" => {
            let format = if command == "export_jsonl" {
                "jsonl"
            } else {
                "html"
            };
            let p = v
                .get("outputPath")
                .and_then(Value::as_str)
                .map(str::to_string);
            match crate::agent::session_export_apply(ctx, format, p) {
                Ok(path) => {
                    crate::corelog::line(&format!("[core] rpc: {command} → {}", path.display()));
                    respond(true, Some(json!({"path": path.to_string_lossy()})), None)
                }
                Err(e) => respond(false, None, Some(e)),
            }
        }
        // Upstream importFromJsonl (the TUI /import half — upstream exposes
        // no RPC import; the command name is the pi-rust house style):
        // copy into the session dir (name-suffixed, never an overwrite;
        // a source already stored is reused in place), then open the copy
        // — the load validates (typed errors) and auto-migrates v1/v2 to
        // v3 (rewriting the copy), and a failed open drops the copy —
        // then swap the active session to it.
        "import_session" => match v.get("path").and_then(Value::as_str) {
            Some(p) => match crate::agent::session_import_apply(ctx, p) {
                Ok((id, name, _msgs)) => {
                    crate::corelog::line(&format!("[core] rpc: imported session {id}"));
                    respond(
                        true,
                        Some(json!({
                            "sessionId": id,
                            "sessionFile": ctx.session.path().to_string_lossy(),
                            "name": name,
                            "cancelled": false,
                        })),
                        None,
                    )
                }
                Err(e) => respond(false, None, Some(e)),
            },
            None => respond(false, None, Some("Usage: /import <path.jsonl>".into())),
        },
        // Upstream shareSession, the local part (the hosted upload is the
        // documented v0 gap — the `note` carries it).
        "share_session" => match crate::agent::session_share_apply(ctx) {
            Ok((dir, note)) => {
                crate::corelog::line(&format!("[core] rpc: share artifacts in {}", dir.display()));
                respond(
                    true,
                    Some(json!({
                        "dir": dir.to_string_lossy(),
                        "files": {
                            "jsonl": dir.join("session.jsonl").to_string_lossy(),
                            "html": dir.join("session.html").to_string_lossy(),
                        },
                        "note": note,
                    })),
                    None,
                )
            }
            Err(e) => respond(false, None, Some(e)),
        },
        // Upstream reportBug, the local part (the upload is the documented
        // v0 gap): the paste-ready report file in the cwd + the
        // `pi.bug-report` session record entry.
        "bug_report" => {
            let hint = v.get("hint").and_then(Value::as_str).map(str::to_string);
            match crate::agent::session_bug_report_apply(ctx, hint) {
                Ok((path, id)) => {
                    crate::corelog::line(&format!(
                        "[core] rpc: bug report {id} → {}",
                        path.display()
                    ));
                    respond(
                        true,
                        Some(json!({"path": path.to_string_lossy(), "id": id})),
                        None,
                    )
                }
                Err(e) => respond(false, None, Some(e)),
            }
        }
        // WP10/E5S3: the extension-UI response line — upstream consumes it
        // silently (it resolves a pending extension_ui_request). pi-rust RPC
        // never emits those requests (core-ext dialogs are answered with the
        // upstream defaults in-process), so there is nothing to resolve —
        // accept-and-ignore keeps a client's stray responses from erroring.
        "extension_ui_response" => {}
        // WP10/E5S3: steering/queue commands. v0 deviation (documented): no
        // mid-turn steering — the message queues as the NEXT sequential run
        // (the same queue `prompt` uses while busy); the disposition is
        // always "queued" (no input handler consumes it in v0).
        "steer" | "follow_up" => {
            let message = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if v.get("images").is_some() {
                crate::corelog::line("[core] rpc: `images` is accepted but unmapped in v0");
            }
            // E5S3 bug round (never a silent success): the agent loop
            // `take()`s its ctx.done oneshot exactly once, on exit — None
            // means the loop is dead (a prior run failed), and a "queued"
            // answer would drop the message. Same liveness gate as
            // clear_queue/compact; the loop dying between the check and the
            // send answers as the honest tail (as for `prompt`).
            if ctx.done.lock().unwrap().is_none() {
                respond(false, None, Some("Agent is not running".to_string()));
            } else {
                // Upstream order (as for `prompt`): the response lands
                // before the queue send.
                respond(true, Some(json!({"disposition":"queued"})), None);
                if ctx.msg_tx.send(crate::agent::Item::User(crate::agent::QueuedUser {
                    text: message,
                    source: "rpc",
                    steps: Vec::new(),
                    images: Vec::new(),
                    compact_summary: crate::model::DEFAULT_COMPACT_SUMMARY.to_string(),
                    custom_trigger: None,
                }))
                .is_err()
                {
                    respond(false, None, Some("Agent is not running".to_string()));
                }
            }
        }
        // v0 has no abort primitive (the run loop is not cancellable):
        // aborting an IDLE session is the upstream no-op; aborting a running
        // one is the honest typed error, never a silent "started aborting".
        "abort" => {
            use std::sync::atomic::Ordering;
            if ctx.run_active.load(Ordering::SeqCst) {
                respond(
                    false,
                    None,
                    Some("abort is not supported while a turn is in progress (v0: no abort primitive)".to_string()),
                );
            } else {
                respond(true, None, None)
            }
        }
        // The agent loop owns the queue (single consumer): the ClearQueue
        // item travels the same channel, so everything queued BEFORE it is
        // drained and its texts returned; everything queued after survives.
        // v0 deviation (documented): no steering/follow-up distinction —
        // every queued message answers under `followUp` — and while a run
        // is in flight the response waits for the run to settle (that is
        // when the queue is actually cleared).
        "clear_queue" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if ctx.done.lock().unwrap().is_none() || ctx.msg_tx.send(crate::agent::Item::ClearQueue(tx)).is_err() {
                respond(false, None, Some("Agent is not running".to_string()));
            } else {
                match rx.await {
                    Ok(texts) => respond(true, Some(json!({"steering": [], "followUp": texts})), None),
                    Err(_) => respond(false, None, Some("Agent is not running".to_string())),
                }
            }
        }
        // WP10/E5S3: the RpcSessionState shape (rpc-types.ts). v0 field
        // simplifications (documented): pendingMessageCount is always 0
        // (the queue is not introspectable outside `clear_queue`);
        // sessionFile is omitted for in-memory sessions; the model is the
        // registry definition when catalogued, else {id, provider}.
        "get_state" => {
            use std::sync::atomic::Ordering;
            let (steering_mode, follow_up_mode) = {
                let m = ctx.queue_modes.lock().unwrap();
                (m.0.clone(), m.1.clone())
            };
            let mut data = json!({
                "thinkingLevel": rpc_active_thinking_level(ctx),
                "isStreaming": ctx.run_active.load(Ordering::SeqCst),
                "isCompacting": ctx.is_compacting.load(Ordering::SeqCst),
                "steeringMode": steering_mode,
                "followUpMode": follow_up_mode,
                "sessionId": ctx.session.id(),
                "autoCompactionEnabled": ctx.auto_compaction.load(Ordering::SeqCst),
                "messageCount": ctx.session.transcript().len(),
                "pendingMessageCount": 0,
            });
            if !ctx.session.is_in_memory() {
                data["sessionFile"] = json!(ctx.session.path().to_string_lossy());
            }
            if let Some(name) = ctx.session.name() {
                data["sessionName"] = json!(name);
            }
            let (p, id) = rpc_active_model(ctx);
            if let (Some(p), Some(i)) = (p, id) {
                data["model"] = rpc_model_json(ctx, &p, &i);
            }
            respond(true, Some(data), None)
        }
        "get_messages" => respond(true, Some(json!({"messages": ctx.session.transcript()})), None),
        // The thin wrapper over set_model_apply (the same cascade the
        // sidecar/core-ext paths run); the registry-miss error is rewritten
        // to the upstream typed-error text.
        "set_model" => {
            let (provider, model_id) = match (
                v.get("provider").and_then(Value::as_str),
                v.get("modelId").and_then(Value::as_str),
            ) {
                (Some(p), Some(m)) => (p.to_string(), m.to_string()),
                _ => {
                    respond(false, None, Some("set_model requires provider and modelId".to_string()));
                    return;
                }
            };
            match crate::agent::set_model_apply(ctx, &provider, &model_id) {
                Ok(()) => respond(true, Some(rpc_model_json(ctx, &provider, &model_id)), None),
                Err(e) => {
                    let e = if e.starts_with("unknown model") {
                        format!("Model not found: {provider}/{model_id}")
                    } else {
                        e
                    };
                    respond(false, None, Some(e))
                }
            }
        }
        // Cycle the registry order (provider/id key order, as
        // `get_available_models` lists it). v0 has no scoped models →
        // isScoped is always false. A one-model registry answers `null`
        // data, as upstream.
        "cycle_model" => {
            let models: Vec<(String, String)> = ctx
                .registry()
                .all_models()
                .map(|m| (m.provider.clone(), m.id.clone()))
                .collect();
            if models.len() <= 1 {
                respond(true, Some(Value::Null), None);
                return;
            }
            let (cp, ci) = rpc_active_model(ctx);
            let next_idx = match cp.zip(ci) {
                Some((p, i)) => models
                    .iter()
                    .position(|(mp, mi)| *mp == p && *mi == i)
                    // E5S3 bug round: an extension-registered model is not
                    // in the registry — upstream's `getNextCycleIndex(-1,
                    // len, "forward")` returns 0: cycle onto the first
                    // (the old null answer contradicted upstream and this
                    // comment).
                    .map_or(0, |idx| (idx + 1) % models.len()),
                None => 0,
            };
            let (np, ni) = &models[next_idx];
            match crate::agent::set_model_apply(ctx, np, ni) {
                Ok(()) => respond(
                    true,
                    Some(json!({
                        "model": rpc_model_json(ctx, np, ni),
                        "thinkingLevel": rpc_active_thinking_level(ctx),
                        "isScoped": false,
                    })),
                    None,
                ),
                Err(e) => respond(false, None, Some(e)),
            }
        }
        "get_available_models" => {
            let models: Vec<Value> = ctx
                .registry()
                .all_models()
                .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
                .collect();
            respond(true, Some(json!({"models": models})), None)
        }
        // Upstream `setThinkingLevel` clamps to the model's levels instead
        // of failing — the same clamp runs here (rpc_clamp_thinking_level),
        // then the existing setter cascade (driver + session + fan-out).
        "set_thinking_level" => match v.get("level").and_then(Value::as_str) {
            Some(level) => {
                let available = rpc_thinking_levels(ctx);
                let effective = rpc_clamp_thinking_level(level, &available);
                crate::agent::set_thinking_level_apply(ctx, Some(&effective));
                respond(true, None, None)
            }
            None => respond(false, None, Some("set_thinking_level requires a level".to_string())),
        },
        // null data when the model does not support thinking (upstream:
        // `cycleThinkingLevel()` returns undefined → `data: null`).
        "cycle_thinking_level" => {
            let (p, id) = rpc_active_model(ctx);
            let reasoning = p
                .zip(id)
                .and_then(|(p, i)| ctx.registry().resolve(&p, &i))
                .map(|m| m.reasoning)
                .unwrap_or(true);
            if !reasoning {
                respond(true, Some(Value::Null), None);
                return;
            }
            let available = rpc_thinking_levels(ctx);
            let current = rpc_active_thinking_level(ctx);
            let next_idx = available
                .iter()
                .position(|l| *l == current)
                .map(|i| (i + 1) % available.len())
                .unwrap_or(0);
            let next = available[next_idx].clone();
            crate::agent::set_thinking_level_apply(ctx, Some(&next));
            respond(true, Some(json!({"level": next})), None)
        }
        "get_available_thinking_levels" => {
            respond(true, Some(json!({"levels": rpc_thinking_levels(ctx)})), None)
        }
        // The modes are stored + reported by get_state; v0 delivers queued
        // input sequentially (no mid-turn steering), so the modes do not
        // change delivery yet (documented deviation).
        "set_steering_mode" | "set_follow_up_mode" => {
            let valid = ["all", "one-at-a-time"];
            match v.get("mode").and_then(Value::as_str) {
                Some(mode) if valid.contains(&mode) => {
                    let mut m = ctx.queue_modes.lock().unwrap();
                    if command == "set_steering_mode" {
                        m.0 = mode.to_string();
                    } else {
                        m.1 = mode.to_string();
                    }
                    respond(true, None, None)
                }
                Some(other) => respond(
                    false,
                    None,
                    Some(format!("Invalid mode: {other} (expected 'all' or 'one-at-a-time')")),
                ),
                None => respond(false, None, Some("mode is required".to_string())),
            }
        }
        // The compact run queues through the agent loop (serialized with
        // any in-flight run — the same channel the TUI /compact uses) and
        // the reply carries the upstream CompactionResult (or the upstream
        // typed error: "Nothing to compact (session too small)" /
        // "Already compacted" / the run failure).
        "compact" => {
            let instructions = v
                .get("customInstructions")
                .and_then(Value::as_str)
                .map(str::to_string);
            let (tx, rx) = tokio::sync::oneshot::channel();
            if ctx.done.lock().unwrap().is_none()
                || ctx
                    .msg_tx
                    .send(crate::agent::Item::Compact(instructions, Some(tx)))
                    .is_err()
            {
                respond(false, None, Some("Agent is not running".to_string()));
            } else {
                match rx.await {
                    Ok(Ok(result)) => respond(true, Some(result), None),
                    Ok(Err(e)) => respond(false, None, Some(e)),
                    Err(_) => respond(false, None, Some("Agent is not running".to_string())),
                }
            }
        }
        // The runtime switch (Core.auto_compaction) — `compaction_settings`
        // reads it, so the next run's auto-compaction trigger honors it;
        // get_state reports it.
        "set_auto_compaction" => match v.get("enabled").and_then(Value::as_bool) {
            Some(enabled) => {
                use std::sync::atomic::Ordering;
                ctx.auto_compaction.store(enabled, Ordering::SeqCst);
                respond(true, None, None)
            }
            None => respond(
                false,
                None,
                Some("set_auto_compaction requires a boolean enabled".to_string()),
            ),
        },
        // The retry policy is settings-driven since E5S13 (settings.json
        // `retry.*` — the upstream policy); a runtime toggle would be a
        // silent no-op, so this answers the typed error instead.
        "set_auto_retry" => respond(
            false,
            None,
            Some("set_auto_retry: not supported in v0 — the retry policy is configured via settings.json `retry` (E5S13); runtime toggling is not supported".to_string()),
        ),
        "abort_retry" => respond(
            false,
            None,
            Some("abort_retry: no retry is in progress in v0 (no agent-level retry)".to_string()),
        ),
        // The bash tool run through the existing executor (session env
        // included), mapped to the upstream BashResult shape. v0 gaps
        // (documented): no BashExecutionMessage — the output is returned to
        // the client but does NOT enter the next prompt's model context
        // (`excludeFromContext` is accepted but moot), and the output is not
        // streamed as bash_execution_update events (the response carries the
        // final result).
        "bash" => match v.get("command").and_then(Value::as_str) {
            Some(cmd) => {
                if v.get("excludeFromContext").is_some() {
                    crate::corelog::line(
                        "[core] rpc: `bash.excludeFromContext` is accepted but moot in v0 (no context injection)",
                    );
                }
                let res =
                    crate::tools::execute_env("bash", &json!({"command": cmd}), &crate::agent::bash_env(ctx))
                        .await;
                let details = &res.details;
                match details.get("exit_code") {
                    Some(code) if code.is_number() => {
                        let text = details
                            .get("output")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| {
                                res.content.as_array().and_then(|a| a.first()).and_then(|b| {
                                    b.get("text").and_then(Value::as_str).map(str::to_string)
                                })
                            })
                            .unwrap_or_default();
                        let mut data = json!({
                            "output": text,
                            "exitCode": code,
                            "cancelled": false,
                            "truncated": details.get("truncated").and_then(Value::as_bool).unwrap_or(false),
                        });
                        if let Some(p) = details.get("fullOutputPath") {
                            data["fullOutputPath"] = p.clone();
                        }
                        respond(true, Some(data), None)
                    }
                    _ => {
                        // Spawn failure / timeout: the executor's error text
                        // as the typed error (no exit code to report).
                        let text = res
                            .content
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(|b| b.get("text").and_then(Value::as_str))
                            .unwrap_or("bash failed")
                            .to_string();
                        respond(false, None, Some(text))
                    }
                }
            }
            None => respond(false, None, Some("bash requires a command".to_string())),
        },
        // v0 runs bash INLINE (the command loop is blocked while it runs),
        // so an abort_bash line can only arrive when no bash is running —
        // the upstream idle no-op (documented limitation: a long-running
        // bash cannot be interrupted by a later command).
        "abort_bash" => respond(true, None, None),
        // Load a different session file and swap onto it (the WP-609
        // resume seam; blocked while a run is in flight — v0 has no abort
        // primitive). v0: the extension `session_before_switch` cancellation
        // event is not wired — cancelled is always false (as for the other
        // session commands).
        "switch_session" => match v.get("sessionPath").and_then(Value::as_str) {
            Some(p) => match crate::agent::session_switch_apply(ctx, p) {
                Ok(id) => {
                    crate::corelog::line(&format!("[core] rpc: switched to session {id}"));
                    respond(true, Some(json!({"cancelled": false})), None)
                }
                Err(e) => respond(false, None, Some(e)),
            },
            None => respond(false, None, Some("switch_session requires a sessionPath".to_string())),
        },
        // The append-order entries (pre-compaction history + abandoned
        // branches included) + the current leaf; the `since` cursor is the
        // entry id — an unknown id is the upstream typed error.
        "get_entries" => {
            let mut entries = ctx.session.entries();
            if let Some(since) = v.get("since").and_then(Value::as_str) {
                match entries
                    .iter()
                    .position(|e| e.get("id").and_then(Value::as_str) == Some(since))
                {
                    Some(i) => entries = entries[i + 1..].to_vec(),
                    None => {
                        respond(false, None, Some(format!("Entry not found: {since}")));
                        return;
                    }
                }
            }
            respond(
                true,
                Some(json!({"entries": entries, "leafId": ctx.session.leaf_id()})),
                None,
            )
        }
        // The last assistant message WITH text (an aborted/tool-only turn
        // is skipped); null when none exists. v0 simplification
        // (documented): a normally-ended empty-text assistant message is
        // not kept as an empty "" reply (upstream's stopReason rule).
        "get_last_assistant_text" => {
            let text = ctx
                .session
                .transcript()
                .iter()
                .rev()
                .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                .find_map(|m| {
                    let t = crate::session::extract_text(m);
                    (!t.is_empty()).then_some(t)
                });
            respond(true, Some(json!({"text": text})), None)
        }
        // Extension commands (the bridge registry: core extensions first,
        // then peers), prompt templates (discovered on demand — the
        // --prompt-template/--no-prompt-templates CLI flags are not part of
        // the RPC surface), and skills (`skill:` prefix). sourceInfo is
        // best-effort: the bridge command registry carries no path/scope.
        "get_commands" => {
            let mut commands = Vec::new();
            for (name, description) in ctx.rt.commands() {
                commands.push(json!({
                    "name": name,
                    "description": description,
                    "source": "extension",
                    "sourceInfo": {"path": Value::Null, "source": "local", "scope": "user", "origin": "top-level"},
                }));
            }
            let cwd = std::path::PathBuf::from(ctx.session.cwd.lock().unwrap().clone());
            for t in crate::templates::discover_with(&ctx.agent_dir, &cwd, ctx.project_trusted, false, &[]) {
                commands.push(json!({
                    "name": t.name,
                    "description": Value::Null,
                    "source": "prompt",
                    "sourceInfo": {"path": t.path.to_string_lossy(), "source": "local",
                        "scope": rpc_source_scope(&t.path, &cwd), "origin": "top-level"},
                }));
            }
            for s in ctx.skills.iter() {
                commands.push(json!({
                    "name": format!("skill:{}", s.name),
                    "description": s.description,
                    "source": "skill",
                    "sourceInfo": {"path": s.file_path.to_string_lossy(), "source": "local",
                        "scope": rpc_source_scope(&s.file_path, &cwd), "origin": "top-level",
                        "baseDir": s.base_dir.to_string_lossy()},
                }));
            }
            respond(true, Some(json!({"commands": commands})), None)
        }
        _ => respond(false, None, Some(format!("Unknown command: {command}"))),
    }
}

/// `--list-sessions`: one NDJSON line per session file under
/// `<agentDir>/sessions/` (recursive) — plus a settings `sessionDir` when
/// set (E5S21): {file, id, cwd, name, updated, entries}.
fn list_sessions_json(agent_dir: &Path, session_dir: Option<&str>) -> Result<()> {
    // WP-609: the shared session listing (same source as the TUI picker).
    let roots = listing_roots(agent_dir, session_dir);
    for s in crate::session::list_roots(&roots) {
        println!(
            "{}",
            json!({
                "file": s.path.to_string_lossy(),
                "id": s.id,
                "cwd": s.cwd,
                "name": s.name,
                "parentSession": s.parent_session,
                "updated": s.updated,
                "entries": s.entries,
            })
        );
    }
    Ok(())
}

/// Resolves a `--resume`/`--fork` reference: an existing file path wins;
/// otherwise it is matched against session ids under the agent dir.
fn resolve_session_ref(agent_dir: &Path, session_dir: Option<&str>, ref_: &str) -> Result<PathBuf> {
    let p = PathBuf::from(ref_);
    if p.exists() {
        return Ok(p);
    }
    for f in crate::session::list_roots(&listing_roots(agent_dir, session_dir))
        .iter()
        .map(|s| s.path.clone())
    {
        let Ok(raw) = std::fs::read_to_string(&f) else {
            continue;
        };
        let Some(first) = raw.lines().next() else {
            continue;
        };
        if let Ok(h) = serde_json::from_str::<Value>(first) {
            if h.get("type").and_then(Value::as_str) == Some("session")
                && h.get("id").and_then(Value::as_str) == Some(ref_)
            {
                return Ok(f.clone());
            }
        }
    }
    let under = listing_roots(agent_dir, session_dir)
        .iter()
        .map(|r| r.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    anyhow::bail!("no session {ref_}: not an existing file and no session id match under {under}")
}

/// The session-listing roots (the default `<agentDir>/sessions` + a
/// settings/flag `sessionDir`) — shared by the CLI listing/resume paths
/// and the E7S2 daemon's store hold (D28).
pub(crate) fn listing_roots(agent_dir: &Path, session_dir: Option<&str>) -> Vec<PathBuf> {
    let mut roots = vec![agent_dir.join("sessions")];
    if let Some(custom) = crate::config::normalized_session_dir(session_dir) {
        roots.push(custom);
    }
    roots
}

// ── E5S12 slice A: one-shot input, sessions, models (upstream cli.md) ──

/// Upstream VALID_THINKING_LEVELS (args.ts).
const VALID_THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Upstream `assertValidSessionId`: ids accept letters, numbers, `.`, `_`,
/// `-` and must start and end with a letter or number (cli.md constraint).
fn valid_session_id(id: &str) -> Result<()> {
    let ok = id.len() >= 1
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric());
    anyhow::ensure!(
        ok,
        "session id '{id}' is invalid: it must be non-empty, contain only alphanumeric characters, '-', '_', and '.', and start and end with an alphanumeric character"
    );
    Ok(())
}

/// E5S12 (`-c/--continue`, upstream SessionManager.continueRecent): the
/// most recently modified session whose header cwd matches — `None` means
/// "create a new session" (upstream behavior, not an error).
fn most_recent_for_cwd(agent_dir: &Path, session_dir: Option<&str>, cwd: &str) -> Option<PathBuf> {
    crate::session::list_roots(&listing_roots(agent_dir, session_dir))
        .into_iter()
        .filter(|s| s.cwd == cwd)
        .max_by_key(|s| s.updated.clone().unwrap_or_default())
        .map(|s| s.path)
}

/// E5S12 (`--session-id` lookup): an exact session-id match across the
/// listing roots (v0: the pi-rust `--resume` id semantics, not upstream's
/// cwd-scoped local lookup).
fn find_session_by_id(agent_dir: &Path, session_dir: Option<&str>, id: &str) -> Option<PathBuf> {
    crate::session::list_roots(&listing_roots(agent_dir, session_dir))
        .into_iter()
        .find(|s| s.id == id)
        .map(|s| s.path)
}

/// E5S12 (`--session <path|id>`, upstream resolveSessionPath): an existing
/// file path wins; otherwise the ref is a session id — an exact match first,
/// then a partial (prefix) match (cli.md "full/partial ID"), first hit in
/// listing order. v0: no cross-cwd fork offer (a typed error names --fork).
fn resolve_session_ref_partial(
    agent_dir: &Path,
    session_dir: Option<&str>,
    ref_: &str,
) -> Result<PathBuf> {
    let p = PathBuf::from(ref_);
    if p.exists() {
        return Ok(p);
    }
    let infos = crate::session::list_roots(&listing_roots(agent_dir, session_dir));
    if let Some(s) = infos.iter().find(|s| s.id == ref_) {
        return Ok(s.path.clone());
    }
    if let Some(s) = infos.iter().find(|s| s.id.starts_with(ref_)) {
        return Ok(s.path.clone());
    }
    let under = listing_roots(agent_dir, session_dir)
        .iter()
        .map(|r| r.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    anyhow::bail!("no session {ref_}: not an existing file and no session id match under {under}")
}

/// E5S12 (upstream file-processor.ts + initial-message.ts): expand the
/// `@file` args into the first prompt — text files inline as
/// `<file name="...">...</file>` blocks (BOM stripped, empty files
/// skipped, missing files a typed error, over-cap files a typed error,
/// binary files a typed error), images as attachments with a
/// `<file name="..."></file>` marker — then join
/// [piped stdin, file text, first message] with no separator (upstream
/// `parts.join("")`); the remaining messages become their own runs (upstream
/// runPrintMode sends them in order). `--image` attachments ride along.
///
/// E5S12 bug round 1: the inline cap — upstream has no size cap, but
/// `std::fs::read` buffered the WHOLE file into the prompt string, the
/// session file and the sidecar (a 50 MB file was fine to buffer, a
/// multi-GB file OOMs the process). Every `@file` read is capped at
/// [`MAX_INLINE_FILE_BYTES`] (text AND images) with a typed error above
/// it; non-image binary content is rejected instead of inlined as lossy
/// replacement-char garbage. Documented in docs/cli-reference.md.
const MAX_INLINE_FILE_BYTES: u64 = 1 << 20; // 1 MiB

/// Reads at most `MAX_INLINE_FILE_BYTES + 1` bytes (the +1 detects the
/// over-cap case WITHOUT buffering the whole file — bounded memory even
/// if the file grows between open and read) and bails with a typed error
/// above the cap.
fn read_file_capped(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("@file: file not found: {}", path.display()))?;
    let mut buf = Vec::new();
    f.by_ref()
        .take(MAX_INLINE_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("@file: reading {}", path.display()))?;
    if buf.len() as u64 > MAX_INLINE_FILE_BYTES {
        bail!(
            "@file: {} is larger than the {} KiB inline cap — pass a smaller file",
            path.display(),
            MAX_INLINE_FILE_BYTES / 1024
        );
    }
    Ok(buf)
}

/// E5S12 slice B: resolve the CLI resource paths (`-e`, `--skill`,
/// `--prompt-template`, `--theme`) — upstream `resolveCliPaths`: `~`
/// expansion, then resolve from the cwd.
fn resolve_resource_paths(cwd: &Path, raw: &[String]) -> Vec<PathBuf> {
    raw.iter()
        .map(|p| {
            let path =
                PathBuf::from(crate::config::expand_tilde(Some(p)).unwrap_or_else(|| p.clone()));
            if path.is_absolute() {
                path
            } else {
                cwd.join(&path)
            }
        })
        .collect()
}

fn build_one_shot_runs(
    messages: &[String],
    file_args: &[String],
    stdin: Option<&str>,
    cwd: &Path,
    image_paths: &[PathBuf],
) -> Result<Vec<RunSpec>> {
    let mut file_text = String::new();
    let mut images: Vec<(String, String)> = Vec::new();
    for f in file_args {
        // Upstream resolveReadPath: `~` expansion + resolve from the cwd.
        let path = PathBuf::from(crate::config::expand_tilde(Some(f)).unwrap_or_else(|| f.clone()));
        let abs = if path.is_absolute() {
            path
        } else {
            cwd.join(&path)
        };
        let bytes = read_file_capped(&abs)?;
        if bytes.is_empty() {
            continue; // upstream: empty files are skipped
        }
        match detect_image_mime(&bytes) {
            Some(mime) => {
                images.push((mime.to_string(), b64(&bytes)));
                file_text.push_str(&format!("<file name=\"{}\"></file>\n", abs.display()));
            }
            None => {
                // E5S12 bug round 1: binary content used to be inlined as
                // lossy replacement-char garbage — reject it with a typed
                // error instead (NUL-byte heuristic, the same family as
                // git's binary detection; images are attachments, checked
                // above, so they are unaffected).
                if bytes.iter().take(8192).any(|&b| b == 0) {
                    bail!(
                        "@file: {} looks like a binary file — only text files and images are inlined",
                        abs.display()
                    );
                }
                let text = String::from_utf8_lossy(&bytes);
                let text = text.trim_start_matches('\u{feff}'); // upstream stripBom
                file_text.push_str(&format!(
                    "<file name=\"{}\">\n{}\n</file>\n",
                    abs.display(),
                    text
                ));
            }
        }
    }
    images.extend(
        image_paths
            .iter()
            .map(|p| read_image_attachment(p))
            .collect::<Result<Vec<_>>>()?,
    );
    let summary = crate::model::DEFAULT_COMPACT_SUMMARY.to_string();
    let mut parts: Vec<&str> = Vec::new();
    if let Some(s) = stdin {
        if !s.is_empty() {
            parts.push(s);
        }
    }
    if !file_text.is_empty() {
        parts.push(&file_text);
    }
    if let Some(m) = messages.first() {
        parts.push(m);
    }
    let mut runs = Vec::new();
    if !parts.is_empty() {
        runs.push(RunSpec {
            text: parts.join(""),
            steps: vec![],
            images,
            compact_summary: summary.clone(),
        });
    }
    for m in messages.iter().skip(1) {
        runs.push(RunSpec {
            text: m.clone(),
            steps: vec![],
            images: vec![],
            compact_summary: summary.clone(),
        });
    }
    Ok(runs)
}

/// E5S12 (`--models`): a resolved scoped model (upstream ScopedModel).
#[derive(Debug)]
struct ScopedModel {
    provider: String,
    model: String,
    thinking: Option<String>,
}

/// E5S12 (`--models <patterns>`, upstream cli.md: "a comma-separated scope
/// for startup and cycling"): resolve each pattern against the available
/// models (bundled catalog + core-native models.json + provider plugins).
/// v0: exact ids and case-insensitive `*` globs (fuzzy matching arrives
/// with model cycling); an optional `:<thinking>` suffix is validated.
/// A pattern matching nothing is a typed error (upstream no-model error).
fn resolve_model_scope(
    patterns: &[String],
    models_json: &crate::models_json::ModelsJson,
    plugins: &crate::provider::plugin::PluginSet,
) -> Result<Vec<ScopedModel>> {
    // The effective model set (bundled wins per provider/id, the documented
    // merged_with rule) — the same union the TUI picker shows. Owned extras
    // are buffered so the borrows below stay alive.
    let mut extras: Vec<crate::registry::Model> = Vec::new();
    extras.extend(models_json.core_models());
    extras.extend(plugins.all_models());
    let mut seen: std::collections::BTreeSet<String> = crate::registry::ModelRegistry::bundled()
        .all_models()
        .map(|m| format!("{}/{}", m.provider, m.id))
        .collect();
    let mut available: Vec<&crate::registry::Model> = crate::registry::ModelRegistry::bundled()
        .all_models()
        .collect();
    for m in extras.iter() {
        let key = format!("{}/{}", m.provider, m.id);
        if seen.insert(key) {
            available.push(m);
        }
    }
    let mut out: Vec<ScopedModel> = Vec::new();
    let mut picked: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for p in patterns {
        let (pat, thinking) = match p.split_once(':') {
            Some((a, b)) => (a, Some(b)),
            None => (p.as_str(), None),
        };
        if let Some(t) = thinking {
            anyhow::ensure!(
                VALID_THINKING_LEVELS.contains(&t),
                "--models: invalid thinking level '{t}' in pattern '{p}' (valid: {})",
                VALID_THINKING_LEVELS.join(", ")
            );
        }
        let (prov_pat, id_pat) = match pat.split_once('/') {
            Some((a, b)) => (Some(a), b),
            None => (None, pat),
        };
        let mut matches: Vec<&crate::registry::Model> = Vec::new();
        for m in &available {
            if let Some(pp) = prov_pat {
                if m.provider != pp {
                    continue;
                }
            }
            let id_match = if id_pat.contains('*') {
                glob_ci(id_pat, &m.id)
            } else {
                m.id == id_pat
            };
            if id_match {
                matches.push(m);
            }
        }
        if matches.is_empty() {
            bail!("--models: no model matches pattern '{p}'");
        }
        for m in matches {
            let key = format!("{}/{}", m.provider, m.id);
            if picked.insert(key) {
                out.push(ScopedModel {
                    provider: m.provider.clone(),
                    model: m.id.clone(),
                    thinking: thinking.map(str::to_string),
                });
            }
        }
    }
    Ok(out)
}

/// E5S12 (upstream buildSessionOptions): apply the startup scope — the
/// default model wins only when in scope; otherwise the first scoped model
/// is selected (with the pattern's `:<thinking>` level, if any).
fn select_scoped_model(
    provider: &str,
    model: Option<String>,
    scoped: &[ScopedModel],
) -> (String, Option<String>, Option<String>) {
    let pick = model
        .as_ref()
        .and_then(|m| {
            scoped
                .iter()
                .find(|s| s.provider == provider && s.model == m.as_str())
        })
        .unwrap_or(&scoped[0]);
    (
        pick.provider.clone(),
        Some(pick.model.clone()),
        pick.thinking.clone(),
    )
}

/// Case-insensitive `*` glob (upstream "case-insensitive globs"); the
/// pattern is short, so the naive backtracking matcher is plenty.
fn glob_ci(pat: &str, s: &str) -> bool {
    let p: Vec<char> = pat.to_lowercase().chars().collect();
    let s: Vec<char> = s.to_lowercase().chars().collect();
    fn rec(p: &[char], s: &[char]) -> bool {
        if p.is_empty() {
            return s.is_empty();
        }
        match p[0] {
            '*' => rec(&p[1..], s) || (!s.is_empty() && rec(p, &s[1..])),
            c => !s.is_empty() && s[0] == c && rec(&p[1..], &s[1..]),
        }
    }
    rec(&p, &s)
}

/// Case-insensitive subsequence fuzzy match (upstream `--list-models`
/// search, pi-tui fuzzyFilter semantics; whitespace in the needle is
/// ignored).
fn fuzzy_subsequence(needle: &str, hay: &str) -> bool {
    let mut it = hay.chars().map(|c| c.to_ascii_lowercase());
    needle
        .chars()
        .filter(|c| *c != ' ')
        .all(|c| it.any(|h| h == c.to_ascii_lowercase()))
}

/// Upstream formatTokenCount (200000 -> "200K", 1500000 -> "1.5M").
fn format_token_count(count: u64) -> String {
    if count >= 1_000_000 {
        let millions = count as f64 / 1_000_000.0;
        if millions.fract() == 0.0 {
            format!("{}M", millions as u64)
        } else {
            format!("{millions:.1}M")
        }
    } else if count >= 1_000 {
        let thousands = count as f64 / 1_000.0;
        if thousands.fract() == 0.0 {
            format!("{}K", thousands as u64)
        } else {
            format!("{thousands:.1}K")
        }
    } else {
        count.to_string()
    }
}

/// E5S12 (`--list-models`, upstream list-models.ts): the available models
/// (bundled catalog + core-native models.json + provider plugins),
/// optionally fuzzy-filtered over `provider id`, sorted by provider then id,
/// printed as the upstream column table.
fn print_model_listing(
    models_json: &crate::models_json::ModelsJson,
    plugins: &crate::provider::plugin::PluginSet,
    search: Option<&str>,
) {
    let mut rows: Vec<(String, String, Option<u64>, Option<u64>, bool, bool)> = Vec::new();
    // A buffer keeps the extra owned Models alive for the borrow.
    let mut extras: Vec<crate::registry::Model> = Vec::new();
    extras.extend(models_json.core_models());
    extras.extend(plugins.all_models());
    let mut seen: std::collections::BTreeSet<String> = crate::registry::ModelRegistry::bundled()
        .all_models()
        .map(|m| format!("{}/{}", m.provider, m.id))
        .collect(); // bundled wins per provider/id (merged_with rule)
    let mut all: Vec<&crate::registry::Model> = crate::registry::ModelRegistry::bundled()
        .all_models()
        .collect();
    for m in extras.iter() {
        let key = format!("{}/{}", m.provider, m.id);
        if seen.insert(key) {
            all.push(m);
        }
    }
    for m in &all {
        rows.push((
            m.provider.clone(),
            m.id.clone(),
            m.context_window,
            m.max_tokens,
            m.reasoning,
            m.input.iter().any(|i| i == "image"),
        ));
    }
    if let Some(s) = search {
        rows.retain(|r| fuzzy_subsequence(s, &format!("{} {}", r.0, r.1)));
    }
    rows.sort();
    if rows.is_empty() {
        if let Some(s) = search {
            println!("No models matching \"{s}\"");
        } else {
            println!("No models available");
        }
        return;
    }
    let headers = [
        "provider", "model", "context", "max-out", "thinking", "images",
    ];
    let cell_of =
        |r: &(String, String, Option<u64>, Option<u64>, bool, bool), i: usize| -> String {
            match i {
                0 => r.0.clone(),
                1 => r.1.clone(),
                2 => r.2.map(format_token_count).unwrap_or_default(),
                3 => r.3.map(format_token_count).unwrap_or_default(),
                4 => (if r.4 { "yes" } else { "no" }).to_string(),
                _ => (if r.5 { "yes" } else { "no" }).to_string(),
            }
        };
    let widths: Vec<usize> = (0..6)
        .map(|i| {
            rows.iter()
                .map(|r| cell_of(r, i).len())
                .chain(std::iter::once(headers[i].len()))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let pad_line = |cells: Vec<String>| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if i == 5 {
                    c.clone() // last column: no trailing padding (upstream)
                } else {
                    format!("{}{}", c, " ".repeat(widths[i].saturating_sub(c.len()) + 2))
                }
            })
            .collect()
    };
    println!(
        "{}",
        pad_line(headers.iter().map(|h| h.to_string()).collect::<Vec<_>>())
    );
    for r in &rows {
        println!(
            "{}",
            pad_line((0..6).map(|i| cell_of(r, i)).collect::<Vec<_>>())
        );
    }
}

#[cfg(test)]
mod e5s12_tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-e5s12-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn session_id_validation_matches_upstream_regex() {
        for ok in ["a", "abc", "a-b_c.d", "x9", "A_B-C.d9"] {
            assert!(valid_session_id(ok).is_ok(), "'{ok}' should be valid");
        }
        for bad in ["", "-a", "a-", ".a", "a.b-", "_x", "a b", "a$b"] {
            assert!(valid_session_id(bad).is_err(), "'{bad}' should be invalid");
        }
    }

    #[test]
    fn glob_ci_matches_upstream_semantics() {
        // Case-insensitive `*` globs over the model id.
        assert!(glob_ci("*sonnet*", "claude-sonnet-4"));
        assert!(glob_ci("gpt-5*", "gpt-5.1"));
        assert!(glob_ci("GPT-5*", "gpt-5.1"));
        assert!(glob_ci("*", "anything"));
        assert!(!glob_ci("*5*", "gpt-4"));
        assert!(glob_ci("sonnet", "sonnet")); // no `*` = exact
        assert!(!glob_ci("sonnet", "sonnet4"));
    }

    #[test]
    fn fuzzy_subsequence_search() {
        assert!(fuzzy_subsequence("gpt5", "openai gpt-5.1"));
        assert!(fuzzy_subsequence("gpt 5", "openai gpt-5.1")); // spaces ignored
        assert!(!fuzzy_subsequence("gpt9", "openai gpt-5.1"));
        assert!(!fuzzy_subsequence("5g", "openai gpt-5.1")); // order matters
    }

    #[test]
    fn format_token_count_matches_upstream() {
        assert_eq!(format_token_count(999), "999");
        assert_eq!(format_token_count(1_000), "1K");
        assert_eq!(format_token_count(200_000), "200K");
        assert_eq!(format_token_count(1_500), "1.5K");
        assert_eq!(format_token_count(1_000_000), "1M");
        assert_eq!(format_token_count(1_500_000), "1.5M");
    }

    #[test]
    fn one_shot_join_is_upstream_order() {
        // [piped stdin, @file text, first message] joined with no separator.
        let d = tmpdir();
        std::fs::write(d.join("f.txt"), "file body").unwrap();
        let runs = build_one_shot_runs(&["msg".into()], &["f.txt".into()], Some("stdin"), &d, &[])
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].text,
            format!(
                "stdin<file name=\"{}\">\nfile body\n</file>\nmsg",
                d.join("f.txt").display()
            )
        );
    }

    #[test]
    fn one_shot_extra_messages_become_own_runs() {
        let d = tmpdir();
        let runs = build_one_shot_runs(&["a".into(), "b".into()], &[], None, &d, &[]).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].text, "a");
        assert_eq!(runs[1].text, "b");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn one_shot_missing_file_is_a_typed_error() {
        let d = tmpdir();
        let err = build_one_shot_runs(&[], &["nope.txt".into()], None, &d, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("file not found"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn one_shot_empty_file_is_skipped() {
        let d = tmpdir();
        std::fs::write(d.join("empty.txt"), "").unwrap();
        let runs =
            build_one_shot_runs(&["m".into()], &["empty.txt".into()], None, &d, &[]).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "m"); // no <file> block for the empty file
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn model_scope_resolves_and_validates() {
        let mj = crate::models_json::ModelsJson::default();
        let plugins = crate::provider::plugin::PluginSet::default();
        let scoped = resolve_model_scope(
            &["openai/gpt-5.1".into(), "azure/gpt-5*".into()],
            &mj,
            &plugins,
        )
        .unwrap();
        assert!(scoped
            .iter()
            .any(|s| s.provider == "openai" && s.model == "gpt-5.1"));
        // Provider-qualified patterns stay in their provider.
        assert!(scoped
            .iter()
            .all(|s| s.provider == "openai" || s.provider == "azure"));
        // A bare (provider-less) pattern matches the id across providers.
        let bare = resolve_model_scope(&["gpt-5*".into()], &mj, &plugins).unwrap();
        let bare_providers = bare
            .iter()
            .map(|s| &s.provider)
            .collect::<std::collections::BTreeSet<_>>();
        assert!(bare_providers.len() > 1, "bare glob should cross providers");
        // The `:<thinking>` suffix rides along and is validated.
        let with_level =
            resolve_model_scope(&["openai/gpt-5.1:high".into()], &mj, &plugins).unwrap();
        assert_eq!(with_level[0].thinking.as_deref(), Some("high"));
        let err = resolve_model_scope(&["no/such-model".into()], &mj, &plugins)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no model matches"), "{err}");
        let err = resolve_model_scope(&["gpt-5:bogus".into()], &mj, &plugins)
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid thinking level"), "{err}");
    }

    #[test]
    fn select_scoped_model_prefers_in_scope_default() {
        let scoped = vec![ScopedModel {
            provider: "openai".into(),
            model: "gpt-5.1".into(),
            thinking: Some("high".into()),
        }];
        // In scope: kept, the pattern's level rides along.
        let (p, m, t) = select_scoped_model("openai", Some("gpt-5.1".into()), &scoped);
        assert_eq!(
            (p, m, t),
            ("openai".into(), Some("gpt-5.1".into()), Some("high".into()))
        );
        // Out of scope (the fake default): the first scoped model wins.
        let (p, m, _) = select_scoped_model("fake", None, &scoped);
        assert_eq!((p, m), ("openai".into(), Some("gpt-5.1".into())));
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;

    const PNG: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2];
    const GIF: &[u8] = b"GIF89a1234";
    const WEBP: &[u8] = b"RIFF\x0c\x00\x00\x00WEBPVP8 ";

    #[test]
    fn detects_supported_mimes() {
        assert_eq!(detect_image_mime(PNG), Some("image/png"));
        assert_eq!(detect_image_mime(JPEG), Some("image/jpeg"));
        assert_eq!(detect_image_mime(GIF), Some("image/gif"));
        assert_eq!(detect_image_mime(WEBP), Some("image/webp"));
        assert_eq!(detect_image_mime(b"plain text"), None);
        assert_eq!(detect_image_mime(b"RIFFxxxxxxx"), None); // RIFF but not WEBP
    }

    #[test]
    fn b64_encodes_std_vectors() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64(b"foob"), "Zm9vYg==");
    }

    #[test]
    fn read_image_attachment_typed_errors() {
        let dir = std::env::temp_dir().join(format!("pi-rust-img-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("a.png");
        std::fs::write(&png, PNG).unwrap();
        let (mime, data) = read_image_attachment(&png).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(data, b64(PNG));
        let missing = dir.join("nope.png");
        let err = read_image_attachment(&missing).unwrap_err().to_string();
        assert!(err.contains("cannot read file"), "{err}");
        let txt = dir.join("b.png");
        std::fs::write(&txt, b"definitely not an image").unwrap();
        let err = read_image_attachment(&txt).unwrap_err().to_string();
        assert!(err.contains("not a supported image format"), "{err}");
    }
}

#[cfg(test)]
mod ext_flag_tests {
    use super::ext_flag_step;
    use std::collections::BTreeMap;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn collects_bare_valued_and_eq_flags_last_wins() {
        let a = args(&["--plan", "--name", "value", "--level=3", "--name", "other"]);
        let mut i = 0;
        let mut f = BTreeMap::new();
        while i < a.len() {
            // (the main loop advances `i` per arm)
            assert!(!ext_flag_step(&a, &mut i, &mut f).unwrap());
            i += 1;
        }
        assert_eq!(
            f,
            std::collections::BTreeMap::from([
                ("level".to_string(), serde_json::json!("3")),
                ("name".to_string(), serde_json::json!("other")),
                ("plan".to_string(), serde_json::json!(true)),
            ])
        );
    }

    #[test]
    fn double_dash_reaches_defensive_error() {
        // The main parse loop owns `--` (positional collection); if it
        // ever leaks into the extension-flag step, fail loudly.
        let a = args(&["--plan", "--"]);
        let mut i = 0;
        let mut f = BTreeMap::new();
        assert!(!ext_flag_step(&a, &mut i, &mut f).unwrap()); // --plan
        i += 1;
        let err = ext_flag_step(&a, &mut i, &mut f).unwrap_err().to_string();
        assert!(
            err.contains("must be handled by the main parse loop"),
            "{err}"
        );
    }
}

#[cfg(test)]
mod e5s3_rpc_surface_tests {
    use super::*;

    /// WP10/E5S3: the binding list — the 33 commands of the pinned
    /// upstream rpc-commands.md (v1.6.0): count + uniqueness + the doc
    /// order anchors. The wire-level guarantee (no `Unknown command` for
    /// any of them) is the e2e in tests/rpc.rs.
    #[test]
    fn rpc_commands_is_the_full_upstream_list() {
        assert_eq!(RPC_COMMANDS.len(), 33);
        let mut seen: std::collections::HashSet<&str> = Default::default();
        for c in RPC_COMMANDS {
            assert!(seen.insert(c), "duplicate command {c}");
        }
        // Doc-order anchors (first of each upstream section).
        assert_eq!(RPC_COMMANDS[0], "prompt");
        assert_eq!(RPC_COMMANDS[6], "get_state");
        assert_eq!(RPC_COMMANDS[8], "set_model");
        assert_eq!(RPC_COMMANDS[11], "set_thinking_level");
        assert_eq!(RPC_COMMANDS[14], "set_steering_mode");
        assert_eq!(RPC_COMMANDS[16], "compact");
        assert_eq!(RPC_COMMANDS[18], "set_auto_retry");
        assert_eq!(RPC_COMMANDS[20], "bash");
        assert_eq!(RPC_COMMANDS[22], "get_session_stats");
        assert_eq!(RPC_COMMANDS[24], "switch_session");
        assert_eq!(RPC_COMMANDS[28], "get_entries");
        assert_eq!(RPC_COMMANDS[32], "get_commands");
        for c in [
            "steer",
            "follow_up",
            "abort",
            "clear_queue",
            "get_messages",
            "cycle_model",
            "get_available_models",
            "cycle_thinking_level",
            "get_available_thinking_levels",
            "set_follow_up_mode",
            "set_auto_compaction",
            "abort_retry",
            "abort_bash",
            "export_html",
            "fork",
            "clone",
            "get_fork_messages",
            "get_tree",
            "get_last_assistant_text",
            "set_session_name",
            "new_session",
        ] {
            assert!(RPC_COMMANDS.contains(&c), "missing {c}");
        }
    }

    /// WP10/E5S3: the thinking-level port of upstream
    /// `getSupportedThinkingLevels` + `clampThinkingLevel` (pi-ai
    /// models.ts): !reasoning -> ["off"]; the base five for a reasoning
    /// model; xhigh/max only via the map; an explicit null excludes;
    /// clamping walks up, then down, then the first available.
    #[test]
    fn thinking_level_port_matches_upstream_rules() {
        // Clamp: exact hit, walk-up, walk-down, unknown -> first.
        let avail = vec!["off".to_string(), "low".to_string(), "high".to_string()];
        assert_eq!(rpc_clamp_thinking_level("low", &avail), "low");
        assert_eq!(rpc_clamp_thinking_level("medium", &avail), "high"); // up from medium
        assert_eq!(rpc_clamp_thinking_level("minimal", &avail), "low"); // down from minimal
        assert_eq!(rpc_clamp_thinking_level("max", &avail), "high"); // above all -> walk down
        assert_eq!(rpc_clamp_thinking_level("nonsense", &avail), "off");
        assert_eq!(rpc_clamp_thinking_level("high", &[]), "off");
    }
}
