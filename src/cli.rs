use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::agent::{Core, EventLog, Item, QueuedUser};
use crate::client::{BridgeClient, Decision, INIT_TIMEOUT_MS};
use crate::model::FakeDriver;
use crate::provider::{build_provider, ProviderDriver};
use crate::session::Session;
use crate::transport;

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
pub const USAGE: &str = "usage: pi-rust [options]

  --extension-dir <path>    extension directory (repeatable; after the project .pi/extensions and the agent dir)
  --agent-dir <path>        agent directory (default: $PI_CODING_AGENT_DIR or ~/.pi/agent)
  --isolated                use a fresh temporary agent dir (hermetic)
  --scenario <path>         scenario JSON (one of --scenario/--prompt/--template)
  --prompt <text>           one prompt (one of --scenario/--prompt/--template)
  --template <name> [args]  expand a prompt template into the prompt (one of the three; args map to $1..$9)
  --image <path>            attach an image to the prompt (repeatable; png/jpeg/gif/webp; needs --prompt/--template)
  --provider <id>           model provider (default: settings or fake)
  --model <id>              model id (default: settings defaultModel)
  --command <name> [args]   run an extension command after ready (repeatable)
  --session-file <path>     explicit session file location
  --resume <file|id>        resume an existing session
  --fork <file|id>          fork a new session from an existing one
  --list-sessions           print the session listing as NDJSON, then exit
  --print-usage             emit a cumulative usage event before the transcript
  -p, --print               print mode: stdout = final assistant text only (same as --mode text)
  --mode <m>                text|json|rpc — text = --print; json = upstream-shaped event stream; rpc = the upstream NDJSON command protocol on stdin/stdout (no --prompt/--scenario)
  --bench                   measure the perf baseline (cold start, idle RSS, bridge throughput), then exit
  --approve, -a             Trust project-local files for this run
  --no-approve, -na         Ignore project-local files for this run
  --tools, -t <list>        tool selection: an allowlist (read,bash,*, mcp__x) or, all-entries, +name/-name modifiers on the default (see --exclude-tools)
  --exclude-tools, -xt <list>  remove tools by name or * pattern (applies to built-ins, MCP, extension tools)
  --no-builtin-tools, -nbt  start with all built-in tools disabled (MCP/extension tools kept)
  --no-tools, -nt           start with all tools disabled (built-ins, extension, MCP)
  --version                 print the version and exit
  -h, --help                show this help and exit

subcommands:
  auth login <provider>     log in to a provider (account or --api-key); --no-browser prints URLs
  ext new <name>            scaffold a new Rust extension into <name>/ (--dir, --pi-ext; see docs/ext-authoring.md)

env: PI_CODING_AGENT_DIR (agent dir, upstream name), PI_RUST_SIDECAR (sidecar entry), PI_RUST_NODE (node binary).
exit codes: 0 clean · 1 fatal (startup/config) · 2 model-script or shutdown failure · 3 degraded (sidecar crashed mid-run; built-ins kept working)
";

/// The permissive extension-flag step of the main parse loop (upstream
/// `unknownFlags` parity): `--name=value` and `--name value` collect
/// (a bare `--name` is boolean `true`), last occurrence wins. `--`
/// ENDS the flag scan (upstream parseArgs: everything after is
/// positional — pi-rust has no positional input, its prompt comes from
/// `--prompt`/`--scenario`/`--template`, so a remainder is an error).
/// Returns `true` when the scan must stop (`--`).
fn ext_flag_step(
    args: &[String],
    i: &mut usize,
    ext_flags: &mut std::collections::BTreeMap<String, Value>,
) -> Result<bool> {
    let arg = &args[*i];
    if arg == "--" {
        if let Some(rest) = args.get(*i + 1) {
            bail!(
                "unexpected positional argument '{rest}' (pi-rust takes its prompt via --prompt, --scenario or --template)\n{USAGE}"
            );
        }
        return Ok(true);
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

pub async fn run() -> Result<i32> {
    // WP-905: cold-start anchor (arg parsing is negligible; sidecar spawn,
    // node startup and init dominate).
    let t0 = std::time::Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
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
            "--provider" => provider_flag = Some(val(&args, &mut i)?),
            "--model" => model_id = Some(val(&args, &mut i)?),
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
                // Upstream parseArgs: `--` ends the flag scan —
                // everything after is positional.
                if ext_flag_step(&args, &mut i, &mut ext_flags)? {
                    break;
                }
            }
            other if other.starts_with("--") && other.len() > 2 => {
                // The extension-flag arm (see `ext_flags`).
                ext_flag_step(&args, &mut i, &mut ext_flags)?;
            }
            other => bail!("unknown argument: {other}\n{USAGE}"),
        }
        i += 1;
    }
    if let Some(m) = out_mode {
        use crate::agent::OutputMode::*;
        if m != Rpc {
            anyhow::ensure!(
                prompt.is_some() || scenario_path.is_some(),
                "{m:?} mode requires --prompt <text> or --scenario <file>"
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

    let cwd = std::env::current_dir().context("cwd")?;

    // WP-610: interactive mode — no --scenario/--prompt and a TTY on stdin.
    // (Computed here because the trust gate (WP-1102) needs it; the TUI
    // block below reuses the value. `--template` counts as a prompt: it
    // expands to one below, before the TUI block is reached.)
    let tui_mode = scenario_path.is_none()
        && prompt.is_none()
        && template_name.is_none()
        && !bench
        && !list_sessions
        && out_mode != Some(crate::agent::OutputMode::Rpc);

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
    let mut skill_warnings: Vec<String> = Vec::new();
    let skills = crate::skills::load(&agent_dir, &cwd, project_trusted, &mut skill_warnings);
    for w in &skill_warnings {
        crate::corelog::line(&format!("[core] skill: {w}"));
    }

    // --scenario/--prompt/--template are mutually exclusive (original flags).
    if scenario_path.is_some() && (prompt.is_some() || template_name.is_some())
        || prompt.is_some() && template_name.is_some()
    {
        bail!("--scenario, --prompt and --template are mutually exclusive");
    }
    if !image_paths.is_empty() && scenario_path.is_some() {
        bail!("--image requires --prompt or --template (v0: no scenario attachments)");
    }
    // --template expands to the prompt (S7); discovery reads
    // <agentDir>/prompts + .pi/prompts.
    if let Some(name) = &template_name {
        let text = crate::templates::apply(
            &agent_dir,
            &cwd,
            project_trusted,
            name,
            &template_args.join(" "),
        )?;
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
            if out_mode == Some(crate::agent::OutputMode::Rpc)
                || bench
                || list_sessions
                || std::io::IsTerminal::is_terminal(&std::io::stdin())
            {
                // rpc: prompts arrive over stdin; --bench / --list-sessions /
                // interactive TUI: no seeded runs.
                (Vec::new(), None)
            } else {
                bail!("--scenario <file>, --prompt <text> or --template <name> is required (or --list-sessions)")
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
        list_sessions_json(&agent_dir, agent_config.session_dir.as_deref())?;
        return Ok(0);
    }

    // WP-702/702c: agent-dir MCP server config (absent file = no servers).
    let mcp_config =
        crate::config::load_mcp_config(&agent_dir).with_context(|| "loading agent mcp config")?;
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
    let (mcp_config, mcp_warnings) =
        crate::config::merge_project_mcp(mcp_config.clone(), &cwd, project_trusted);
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
    let (provider_name, model_id) = crate::config::resolve_provider_flags(
        provider_flag.as_deref(),
        model_id.as_deref(),
        &agent_config,
    )?;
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
    let provider: Option<ProviderDriver> =
        if let Some(owner) = models_json.owner(&provider_name, model_id.as_deref().unwrap_or("")) {
            Some(crate::models_json::build_driver(
                owner,
                model_id.as_deref().unwrap(),
                &agent_dir,
            )?)
        } else if let Some(pl) = plugins.provider(&provider_name).cloned() {
            // E4S1: a provider plugin — the core serves it itself (the
            // vtable stream, never the bridge; same ownership as
            // models.json/kimi-coding).
            Some(plugins.driver(&pl, model_id.as_deref(), &agent_dir)?)
        } else if builtin {
            build_provider(&provider_name, model_id.as_deref(), &agent_dir)?
        } else {
            None
        };
    // A models.json provider the core cannot serve natively: typed error,
    // no crash (E3S1) — the model is unknown to the provider, or its api is
    // not core-native yet (e.g. `anthropic-messages`).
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
        match def.api.as_deref() {
            Some(api) => anyhow::bail!(
                "models.json provider {provider_name} uses api {api:?}, which is not core-native yet (the core streams `openai-completions` only)"
            ),
            None => anyhow::bail!(
                "models.json provider {provider_name} has no `api` (the core streams `openai-completions` only)"
            ),
        }
    }
    let fake_mode = builtin && provider.is_none();
    // E5S2: the initial thinking level (config `defaultThinkingLevel`) must
    // reach the driver (built without one) — same source the Core model
    // tuple below is initialized with.
    if let (Some(d), Some(l)) = (
        provider.as_ref(),
        agent_config.default_thinking_level.as_deref(),
    ) {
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
            anyhow::bail!(
                "--image requires a provider model (the fake driver has no image support)"
            );
        }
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

    // Session file: --resume/--fork continue an existing session;
    // --session-file points at one; else the upstream layout under the
    // agent dir (`<agentDir>/sessions/<encoded-cwd>/<ISO>_<id>.jsonl`).
    if resume_ref.is_some() && fork_ref.is_some() {
        anyhow::bail!("--resume and --fork are mutually exclusive");
    }
    let (session_file, existing, fork_from) = match (&resume_ref, &fork_ref) {
        (Some(r), _) => (
            resolve_session_ref(&agent_dir, agent_config.session_dir.as_deref(), r)?,
            true,
            None,
        ),
        (None, Some(r)) => {
            let old = resolve_session_ref(&agent_dir, agent_config.session_dir.as_deref(), r)?;
            let dir = old
                .parent()
                .context("forked session file has no parent dir")?;
            let ts = crate::session::now_iso().replace(":", "-");
            (
                dir.join(format!("{}_{}.jsonl", ts, uuid::Uuid::new_v4())),
                false,
                Some(old),
            )
        }
        _ => {
            let sf = session_file.unwrap_or_else(|| {
                // E5S21: a settings `sessionDir` holds files directly (the
                // upstream flat layout); else the default per-cwd dir.
                let dir = match crate::config::normalized_session_dir(
                    agent_config.session_dir.as_deref(),
                ) {
                    Some(custom) => custom,
                    None => agent_dir
                        .join("sessions")
                        .join(crate::session::encode_cwd(&cwd.to_string_lossy())),
                };
                std::fs::create_dir_all(&dir).ok();
                let ts = crate::session::now_iso().replace(":", "-");
                dir.join(format!("{}_{}.jsonl", ts, uuid::Uuid::new_v4()))
            });
            let exists = sf.exists();
            (sf, exists, None)
        }
    };
    let session = Arc::new(match fork_from {
        Some(old) => Session::fork(&old, &session_file).context("forking session")?,
        _ if existing => Session::load(&session_file).context("resuming session")?,
        _ => Session::create(session_file.clone(), &cwd.to_string_lossy())
            .context("creating session file")?,
    });

    // WP-1208 (ADR 0004): the core OWNS extension discovery — it scans
    // `<cwd>/.pi/extensions` (project scope) → `<agentDir>/extensions`
    // (agent scope) → each `--extension-dir` in order (CLI scope) and
    // classifies each candidate: a directory with a `pi-ext.toml` manifest
    // → a Rust peer (spawned below), TS shapes → the explicit sidecar list
    // (v7 `init.extensions`). A missing/invalid manifest or bin is a clean
    // diagnostic + skip (the other extensions still load); project-scope
    // Rust peers are inert unless the project is trusted (the WP-1102
    // resolution, reused — no fork of the trust gate).
    let discovery = crate::discovery::discover(&cwd, &agent_dir, &ext_dirs, project_trusted);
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
        model: Arc::new(Mutex::new((
            initial_model,
            agent_config.default_thinking_level.clone(),
        ))),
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
        shell_path: crate::config::expand_tilde(agent_config.shell_path.as_deref()),
        active_tools: Mutex::new(None),
        tool_selection,
        out_mode: out_mode.unwrap_or(crate::agent::OutputMode::Ndjson),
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
    });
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
        let tui_templates = crate::templates::discover(&agent_dir, &cwd, project_trusted);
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
        if let Some(e) = kb_error {
            app.last_error = Some(format!("keybindings: {e}"));
        }
        // WP-607: the `theme` setting selects the starting theme (a
        // `light/dark` auto pair takes its dark side in v0). An invalid name
        // keeps the built-in dark theme and reports in the status bar.
        if let Some(setting) = agent_config.theme.as_deref() {
            if let Some(name) = crate::tui::theme::resolve_theme_setting(Some(setting)) {
                match crate::tui::theme::Theme::load(&agent_dir, &name) {
                    Ok(t) => {
                        app.theme = t;
                    }
                    Err(e) => {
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
            crate::config::normalized_session_dir(agent_config.session_dir.as_deref()),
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
                let _ = compact_tx.send(crate::agent::Item::Compact(instructions));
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
/// surface). `prompt` is the v0 command; responses and session events
/// share stdout (events through the json writer, responses here).
/// stdin EOF -> 0, SIGTERM (unix) / ctrl+c (windows) -> 143.
async fn rpc_command_loop(ctx: Arc<crate::agent::Core>) -> i32 {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    // WP-1008: tokio::signal::unix is not available on windows — the
    // console ctrl+c is the platform equivalent of the SIGTERM kill.
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    let mut exit_code = 0i32;
    loop {
        #[cfg(unix)]
        let term_fut = sigterm.recv();
        #[cfg(not(unix))]
        let term_fut = tokio::signal::ctrl_c();
        tokio::select! {
            _ = term_fut => {
                exit_code = 143;
                break;
            }
            line = lines.next_line() => match line {
                Ok(Some(l)) => handle_rpc_line(&ctx, &l),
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

fn handle_rpc_line(ctx: &Arc<crate::agent::Core>, line: &str) {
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

/// E5S21: the session listing roots — the default `<agentDir>/sessions`
/// plus a settings/flag `sessionDir` when set.
fn listing_roots(agent_dir: &Path, session_dir: Option<&str>) -> Vec<PathBuf> {
    let mut roots = vec![agent_dir.join("sessions")];
    if let Some(custom) = crate::config::normalized_session_dir(session_dir) {
        roots.push(custom);
    }
    roots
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
    fn double_dash_ends_the_scan() {
        // `--` at the end: the scan stops, nothing is collected after.
        let a = args(&["--plan", "--"]);
        let mut i = 0;
        let mut f = BTreeMap::new();
        assert!(!ext_flag_step(&a, &mut i, &mut f).unwrap()); // --plan
        i += 1;
        assert!(ext_flag_step(&a, &mut i, &mut f).unwrap()); // -- -> stop
        assert_eq!(
            f,
            std::collections::BTreeMap::from([("plan".to_string(), serde_json::json!(true))])
        );
    }

    #[test]
    fn double_dash_with_remainder_is_an_error() {
        // Everything after `--` is positional upstream; pi-rust has no
        // positional input, so the first remainder is an error.
        let a = args(&["--", "hello", "--plan"]);
        let mut i = 0;
        let mut f = BTreeMap::new();
        let err = ext_flag_step(&a, &mut i, &mut f).unwrap_err().to_string();
        assert!(
            err.contains("unexpected positional argument 'hello'"),
            "{err}"
        );
        // The positional is never collected as a flag.
        assert!(f.is_empty());
    }
}
