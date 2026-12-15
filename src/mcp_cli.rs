//! E5S9: `pi mcp` — add, remove, and check MCP servers outside a session
//! (upstream `extensions/mcp/cli.ts` + docs/mcp.md, pinned). The v0 slice
//! manages the agent-dir `mcp.json` (the task's binding scope); OAuth
//! `login`/`logout` are typed rejections naming the E3S6 backlog (D17, PO
//! 2026-11-24) — no OAuth implementation (that ships with E3S6).
//!
//! v0 deviations (documented): no `--local` project file and no OAuth
//! `add` flags (the agent-dir file is the scoped surface); `list` rewrites
//! nothing but reports live state through the core's MCP host (a connection
//! per enabled server, like upstream); mcp.json rewrites normalize key order
//! (serde_json has no `preserve_order` in this workspace) and indent to two
//! spaces — the entries themselves are untouched.

use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HELP: &str = "\
Usage:
  pi mcp add <server> [options] [--] <command> [args...]
  pi mcp add <server> [options] --url <url>
  pi mcp remove <server>
  pi mcp list
  pi mcp login <server>
  pi mcp logout <server>

Configure and check MCP servers without starting a session.
Reads ~/.pi/agent/mcp.json (or $PI_CODING_AGENT_DIR).

Commands:
  add <server>            Add or replace a server in mcp.json
  remove <server>         Remove a server from mcp.json
  list                    Show state, tools, and errors (exits 1 on failure)
  login <server>          Sign in through the browser (E3S6 backlog — not implemented)
  logout <server>         Delete the stored OAuth credentials (E3S6 backlog — not implemented)

Options for add:
  --url <url>             Streamable HTTP server URL (instead of a command)
  --env <KEY=VALUE>       Environment variable for a stdio server (repeatable)
  --cwd <dir>             Working directory for a stdio server
  --exposure <mode>       codemode (default), deferred, direct, or hidden
  --description <text>    What the server offers, shown in the system prompt

Other:
  --help, -h              Show this help";

const HELP_HINT: &str = "Use \"pi mcp --help\" for usage.";

/// One parsed `--name value` option (upstream `parseOptions`, v0 subset:
/// no `--local`, no OAuth flags).
struct Parsed {
    positional: Vec<String>,
    values: Vec<(String, String)>,
    lists: Vec<(String, String)>,
}

fn parse_options(
    args: &[String],
    known: &[&str],
    list_opts: &[&str],
    max_positionals: usize,
) -> Result<Parsed, String> {
    let mut out = Parsed {
        positional: Vec::new(),
        values: Vec::new(),
        lists: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" || out.positional.len() >= max_positionals {
            // `--` ends the options (as does reaching the positional cap:
            // the remaining arguments are the command's own, upstream).
            out.positional
                .extend(args[if *arg == "--" { i + 1 } else { i }..].iter().cloned());
            break;
        }
        if !arg.starts_with("--") {
            out.positional.push(arg.clone());
            i += 1;
            continue;
        }
        let name = &arg[2..];
        if !known.contains(&name) {
            return Err(format!("Unknown option {arg}.\n{HELP_HINT}"));
        }
        let value = args
            .get(i + 1)
            .ok_or_else(|| format!("--{name} needs a value."))?;
        if list_opts.contains(&name) {
            out.lists.push((name.to_string(), value.clone()));
        } else {
            out.values.push((name.to_string(), value.clone()));
        }
        i += 2;
    }
    Ok(out)
}

fn value_of(parsed: &Parsed, name: &str) -> Option<String> {
    parsed
        .values
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

fn parse_pairs(option: &str, pairs: &[(String, String)]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (_, pair) in pairs {
        let Some((k, v)) = pair.split_once('=') else {
            return Err(format!("--{option} expects KEY=VALUE, got \"{pair}\"."));
        };
        if k.is_empty() {
            return Err(format!("--{option} expects KEY=VALUE, got \"{pair}\"."));
        }
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

/// Upstream `validateMcpServerConfig` name rule: letters, digits, `_`, `-`.
fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A sibling path of `path` with `suffix` appended to the file name
/// (`mcp.json` → `mcp.json.lock` / `mcp.json.tmp`).
fn sidecar_name(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("mcp.json");
    path.with_file_name(format!("{name}{suffix}"))
}

/// Removes its lock file on drop.
struct ConfigLock(PathBuf);

impl Drop for ConfigLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Whether an `open(create_new)` error on the lock file means "another process
/// holds it" (retry) rather than a real failure. On Windows a racing
/// `create_new`/open surfaces as ERROR_ACCESS_DENIED (5) or
/// ERROR_SHARING_VIOLATION (32) instead of ERROR_FILE_EXISTS — os error 5 was
/// the `e5s9_mcp_add_concurrent_no_lost_entries` Windows CI failure.
fn is_lock_contention(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::AlreadyExists {
        return true;
    }
    if cfg!(windows) && matches!(e.raw_os_error(), Some(5) | Some(32)) {
        return true;
    }
    false
}

/// Takes the `mcp.json.lock` lock file across the whole read-modify-write
/// (bug round 1: 20 concurrent `pi mcp add` runs lost 5 entries — the
/// read-modify-write had no locking). std-only advisory lock: `create_new`
/// on the lock file, brief retry, then a typed error. A lock file older
/// than 30 s is stale (its holder crashed) and is stolen. A racing create
/// on Windows can surface as ACCESS_DENIED/SHARING_VIOLATION — those are
/// contention too (see `is_lock_contention`), not failures.
fn lock_config(path: &Path) -> Result<ConfigLock, String> {
    let lock = sidecar_name(path, ".lock");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
        {
            Ok(_) => return Ok(ConfigLock(lock)),
            Err(e) if is_lock_contention(&e) => {
                let stale = std::fs::metadata(&lock)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age > Duration::from_secs(30));
                if stale {
                    let _ = std::fs::remove_file(&lock);
                    continue;
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "another `pi mcp` process is editing the config (lock {}); retry",
                        lock.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("{}: {e}", lock.display())),
        }
    }
}

/// Read an `mcp.json` (an empty config when missing), let `edit` change its
/// `mcpServers`, and write it back (upstream `editMcpServers`; the file is
/// created when missing, other content kept). Returns whether `edit` applied.
fn edit_mcp_servers(
    path: &Path,
    edit: &mut dyn FnMut(&mut serde_json::Map<String, Value>) -> bool,
) -> Result<bool, String> {
    // Lock across the whole edit (bug round 1) — dropped on any return.
    let _lock = lock_config(path)?;
    let text = if path.exists() {
        Some(std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?)
    } else {
        None
    };
    let mut parsed: Value = match text.as_deref() {
        Some(t) => serde_json::from_str(t.strip_prefix('\u{feff}').unwrap_or(t))
            .map_err(|e| format!("{}: {e}", path.display()))?,
        None => json!({}),
    };
    let edited = {
        let Some(root) = parsed.as_object_mut() else {
            return Err(format!(
                "{}: expected an object with an \"mcpServers\" object",
                path.display()
            ));
        };
        if let Some(servers) = root.get("mcpServers") {
            if !servers.is_object() {
                return Err(format!(
                    "{}: expected an object with an \"mcpServers\" object",
                    path.display()
                ));
            }
        }
        edit(root)
    };
    if !edited {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    // v0: the rewrite normalizes to two-space indent + sorted keys
    // (serde_json has no preserve_order here) — entries untouched.
    // Atomic write (bug round 1): temp file + rename — a crash mid-write
    // can no longer leave a corrupt mcp.json. Serialized by the lock above,
    // so the fixed temp name cannot collide.
    let out = serde_json::to_string_pretty(&parsed).map_err(|e| e.to_string())?;
    let tmp = sidecar_name(path, ".tmp");
    std::fs::write(&tmp, format!("{out}\n")).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })?;
    Ok(true)
}

/// `pi mcp add` (upstream `cli.ts` `add`, v0 subset).
fn add(args: &[String], agent_dir: &Path) -> Result<i32, String> {
    let usage = format!("Usage: pi mcp add <server> [options] (--url <url> | [--] <command> [args...])\n{HELP_HINT}");
    let parsed = parse_options(
        args,
        &[
            "url",
            "env",
            "cwd",
            "exposure",
            "description",
            "header",
            "bearer-token-env-var",
        ],
        &["env", "header"],
        2,
    )
    .map_err(|e| format!("{e}\n{usage}"))?;
    if parsed.positional.is_empty() {
        return Err(usage);
    }
    let name = parsed.positional[0].clone();
    let command = parsed.positional[1..].to_vec();
    let url = value_of(&parsed, "url");
    // Upstream: exactly one of --url or a command (both or neither = usage).
    if url.is_some() != command.is_empty() {
        return Err(usage);
    }
    if !valid_server_name(&name) {
        return Err(format!(
            "MCP server name \"{name}\" may contain only letters, digits, _, and -."
        ));
    }
    let exposure = value_of(&parsed, "exposure");
    if let Some(e) = &exposure {
        let e = if e == "codemode-deferred" {
            "codemode"
        } else {
            e.as_str()
        };
        if !["codemode", "deferred", "direct", "hidden"].contains(&e) {
            return Err(format!(
                "\"exposure\" must be one of \"codemode\", \"deferred\", \"direct\", \"hidden\" (got \"{e}\")."
            ));
        }
    }
    let http_only = ["header", "bearer-token-env-var"];
    let stdio_only = ["env", "cwd"];
    let misplaced = if url.is_some() {
        http_only.as_slice()
    } else {
        stdio_only.as_slice()
    }
    .iter()
    .find(|o| value_of(&parsed, o).is_some() || parsed.lists.iter().any(|(k, _)| k == *o));
    if let Some(o) = misplaced {
        return Err(format!(
            "--{o} only applies to {}.",
            if url.is_some() {
                "HTTP servers (--url)"
            } else {
                "stdio servers"
            }
        ));
    }
    let mut config = serde_json::Map::new();
    if let Some(url) = &url {
        if !matches!(url.parse::<reqwest::Url>(), Ok(u) if matches!(u.scheme(), "http" | "https")) {
            return Err(format!("\"url\" must be http(s) (got \"{url}\")."));
        }
        config.insert("url".into(), json!(url));
        let mut headers = serde_json::Map::new();
        for (k, v) in parse_pairs("header", &parsed.lists)? {
            headers.insert(k, json!(v));
        }
        if let Some(bearer) = value_of(&parsed, "bearer-token-env-var") {
            headers.insert(
                "Authorization".into(),
                json!(format!("Bearer ${{{bearer}}}")),
            );
        }
        if !headers.is_empty() {
            config.insert("headers".into(), Value::Object(headers));
        }
    } else {
        let (executable, command_args) = command.split_first().unwrap();
        config.insert("command".into(), json!(executable));
        if !command_args.is_empty() {
            config.insert("args".into(), json!(command_args));
        }
        let env = parse_pairs("env", &parsed.lists)?;
        if !env.is_empty() {
            let mut env_map = serde_json::Map::new();
            for (k, v) in env {
                env_map.insert(k, json!(v));
            }
            config.insert("env".into(), Value::Object(env_map));
        }
        if let Some(cwd) = value_of(&parsed, "cwd") {
            config.insert("cwd".into(), json!(cwd));
        }
    }
    if let Some(e) = &exposure {
        let e = if e == "codemode-deferred" {
            "codemode"
        } else {
            e.as_str()
        };
        config.insert("exposure".into(), json!(e));
    }
    if let Some(d) = value_of(&parsed, "description") {
        config.insert("description".into(), json!(d));
    }
    let path = agent_dir.join("mcp.json");
    let config = Value::Object(config);
    // Upstream `addMcpServerConfig`: the edit always applies (the entry is
    // written); `replaced` reports whether a same-name entry existed.
    let mut replaced = false;
    edit_mcp_servers(&path, &mut |servers| {
        let target = servers.entry("mcpServers").or_insert_with(|| json!({}));
        let target = target.as_object_mut().expect("mcpServers object");
        replaced = target.insert(name.clone(), config.clone()).is_some();
        true
    })
    .map_err(|e| format!("Could not update {}: {e}", path.display()))?;
    println!(
        "{} global MCP server \"{name}\" in {}.",
        if replaced { "Replaced" } else { "Added" },
        path.display()
    );
    println!("Check it with: pi mcp list");
    Ok(0)
}

/// `pi mcp remove` (upstream `cli.ts` `remove`, v0 subset).
fn remove(args: &[String], agent_dir: &Path) -> Result<i32, String> {
    let usage = format!("Usage: pi mcp remove <server>\n{HELP_HINT}");
    let parsed = parse_options(args, &[], &[], 1).map_err(|e| format!("{e}\n{usage}"))?;
    let Some(name) = parsed.positional.first().cloned() else {
        return Err(usage);
    };
    if parsed.positional.len() > 1 {
        return Err(usage);
    }
    let path = agent_dir.join("mcp.json");
    let removed = edit_mcp_servers(&path, &mut |servers| {
        let Some(map) = servers.get_mut("mcpServers").and_then(Value::as_object_mut) else {
            return false;
        };
        map.remove(name.as_str()).is_some()
    })
    .map_err(|e| format!("Could not update {}: {e}", path.display()))?;
    if removed {
        println!(
            "Removed global MCP server \"{name}\" from {}.",
            path.display()
        );
        return Ok(0);
    }
    // Upstream error shape: name the configured servers.
    let configured = crate::config::load_mcp_config(agent_dir)
        .ok()
        .flatten()
        .and_then(|c| c.get("mcpServers").cloned())
        .and_then(|m| {
            m.as_object()
                .map(|o| o.keys().cloned().collect::<Vec<_>>().join(", "))
        })
        .unwrap_or_else(|| "none".to_string());
    Err(format!(
        "No global MCP server named \"{name}\" in {}. Configured: {configured}.",
        path.display()
    ))
}

/// `pi mcp list` (upstream `cli.ts` `list`): connect every enabled server
/// through the core's MCP host and print state, tools, and errors; exit 1
/// when an entry is invalid or an enabled server is not connected.
async fn list(agent_dir: &Path, cwd: &Path) -> Result<i32, String> {
    let cfg = crate::config::load_mcp_config(agent_dir)
        .map_err(|e| format!("loading agent mcp config: {e}"))?;
    let (host, warnings) = crate::mcp::McpHost::new(cfg.as_ref(), cwd);
    for w in &warnings {
        eprintln!("config error: {w}");
    }
    // The server log messages land in the agent dir's mcp.log (upstream).
    crate::mcp::set_log_file(agent_dir.join("mcp.log"));
    let host = Arc::new(host);
    host.start();
    // Upstream `list` waits for every connection (getClient per server).
    host.await_all_settled().await;
    for line in host.status_lines() {
        println!("{line}");
    }
    let failed = !warnings.is_empty() || host.has_failed();
    host.close().await;
    Ok(if failed { 1 } else { 0 })
}

/// The typed E3S6 rejection (D17; PO 2026-11-24): OAuth stays out of this
/// slice — `login`/`logout` exist as commands naming the backlog.
fn oauth_rejection(command: &str, args: &[String]) -> Result<i32, String> {
    let usage = format!("Usage: pi mcp {command} <server>\n{HELP_HINT}");
    let parsed =
        parse_options(args, &["local", "timeout"], &[], 1).map_err(|e| format!("{e}\n{usage}"))?;
    let Some(name) = parsed.positional.first().cloned() else {
        return Err(usage);
    };
    if parsed.positional.len() > 1 {
        return Err(usage);
    }
    eprintln!(
        "`pi mcp {command} {name}` is not implemented in pi-rust yet: MCP OAuth sign-in ships with E3S6 (D17 backlog, PO 2026-11-24)."
    );
    Ok(1)
}

/// Run `pi mcp <args>`; the exit code (0 clean, 1 error — upstream shape).
/// `agent_dir` overrides the resolution (flag > `PI_CODING_AGENT_DIR` >
/// `~/.pi/agent`; production passes None — the subcommand short-circuits
/// before the global `--agent-dir` parse, like `auth`).
pub async fn run(args: &[String], cwd: &Path, agent_dir: Option<&Path>) -> Result<i32> {
    let agent_dir = match agent_dir {
        Some(p) => p.to_path_buf(),
        None => crate::config::resolve_agent_dir(
            None,
            std::env::var("PI_CODING_AGENT_DIR").ok().as_deref(),
            &std::env::var("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(".")),
        ),
    };
    let (command, rest) = match args.split_first() {
        Some((c, r)) => (c.as_str(), r.to_vec()),
        None => {
            println!("{HELP}");
            return Ok(0);
        }
    };
    // Upstream: help anywhere in the args (including as the command itself).
    if command == "help" || args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return Ok(0);
    }
    let code = match command {
        "add" => add(&rest, &agent_dir),
        "remove" => remove(&rest, &agent_dir),
        "list" => list(&agent_dir, cwd).await,
        "login" => oauth_rejection("login", &rest),
        "logout" => oauth_rejection("logout", &rest),
        other => Err(format!("Unknown mcp command \"{other}\".\n{HELP_HINT}")),
    };
    match code {
        Ok(code) => Ok(code),
        Err(e) => {
            eprintln!("error: {e}");
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pi-rust-mcpcli-{}-{}-{tag}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn add_remove_roundtrip_preserves_entries() {
        let dir = tmp_dir("roundtrip");
        // An existing file with another entry + an unrelated top-level key.
        let path = dir.join("mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"other":{"command":"node","args":["o.mjs"]}},"autoEnableCodemode":false}"#,
        )
        .unwrap();
        // add (stdio): command + args after `--`.
        let code = run(
            &[
                "add".into(),
                "fs".into(),
                "--".into(),
                "npx".into(),
                "-y".into(),
                "pkg".into(),
            ],
            &dir,
            Some(&dir),
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(cfg["mcpServers"]["fs"]["command"], "npx");
        assert_eq!(cfg["mcpServers"]["fs"]["args"], json!(["-y", "pkg"]));
        // The existing entry + the unrelated key are untouched.
        assert_eq!(cfg["mcpServers"]["other"]["command"], "node");
        assert_eq!(cfg["autoEnableCodemode"], false);
        // add replaces by name (the url form drops the command fields).
        run(
            &[
                "add".into(),
                "fs".into(),
                "--url".into(),
                "http://127.0.0.1:9/m".into(),
            ],
            &dir,
            Some(&dir),
        )
        .await
        .unwrap();
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(cfg["mcpServers"]["fs"]["url"], "http://127.0.0.1:9/m");
        assert!(cfg["mcpServers"]["fs"].get("command").is_none());
        // remove: the entry goes, the other stays.
        let code = run(&["remove".into(), "fs".into()], &dir, Some(&dir))
            .await
            .unwrap();
        assert_eq!(code, 0);
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(cfg["mcpServers"].get("fs").is_none());
        assert_eq!(cfg["mcpServers"]["other"]["command"], "node");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unknown_name_and_validation_are_typed_errors() {
        let dir = tmp_dir("errors");
        // remove: unknown name → exit 1 (the typed error names the
        // configured servers on stderr); the file stays untouched.
        let path = dir.join("mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"docs":{"url":"http://127.0.0.1:1/m"}}}"#,
        )
        .unwrap();
        let code = run(&["remove".into(), "nope".into()], &dir, Some(&dir))
            .await
            .unwrap();
        assert_eq!(code, 1);
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(cfg["mcpServers"]["docs"].is_object());
        // add: neither command nor url → usage error.
        assert_eq!(
            run(&["add".into(), "x".into()], &dir, Some(&dir))
                .await
                .unwrap(),
            1
        );
        // add: bad name charset.
        assert_eq!(
            run(
                &[
                    "add".into(),
                    "bad name".into(),
                    "--url".into(),
                    "http://127.0.0.1:1/m".into()
                ],
                &dir,
                Some(&dir),
            )
            .await
            .unwrap(),
            1
        );
        // add: bad exposure.
        assert_eq!(
            run(
                &[
                    "add".into(),
                    "x".into(),
                    "--url".into(),
                    "http://127.0.0.1:1/m".into(),
                    "--exposure".into(),
                    "loud".into()
                ],
                &dir,
                Some(&dir),
            )
            .await
            .unwrap(),
            1
        );
        // add: unknown option.
        assert_eq!(
            run(
                &[
                    "add".into(),
                    "x".into(),
                    "--bogus".into(),
                    "1".into(),
                    "--url".into(),
                    "http://127.0.0.1:1/m".into()
                ],
                &dir,
                Some(&dir),
            )
            .await
            .unwrap(),
            1
        );
        // Nothing was written by the failed adds.
        let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(cfg["mcpServers"].as_object().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn login_logout_are_typed_rejections_naming_e3s6() {
        let dir = tmp_dir("oauth");
        for command in ["login", "logout"] {
            let code = run(&[command.into(), "docs".into()], &dir, Some(&dir))
                .await
                .unwrap();
            assert_eq!(code, 1, "{command} exits 1");
        }
        // Missing server name → usage error, still exit 1.
        let code = run(&["login".into()], &dir, Some(&dir)).await.unwrap();
        assert_eq!(code, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn help_and_unknown_command() {
        let dir = tmp_dir("help");
        let code = run(&[], &dir, Some(&dir)).await.unwrap();
        assert_eq!(code, 0);
        let code = run(&["bogus".into()], &dir, Some(&dir)).await.unwrap();
        assert_eq!(code, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_options_cap_and_double_dash() {
        // Upstream `parseOptions`: `--` ends the options; reaching the
        // positional cap swallows the remainder (the command's own args).
        let args: Vec<String> = ["srv", "--", "cmd", "--flag", "x"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let p = parse_options(&args, &["url"], &[], 2).unwrap();
        assert_eq!(p.positional, ["srv", "cmd", "--flag", "x"]);
        // A known option before the cap is parsed.
        let args: Vec<String> = ["--url", "http://x/m", "srv"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let p = parse_options(&args, &["url"], &[], 2).unwrap();
        assert_eq!(value_of(&p, "url").unwrap(), "http://x/m");
        assert_eq!(p.positional, ["srv"]);
        // An unknown option is an error.
        let args: Vec<String> = ["--nope".to_string()].to_vec();
        assert!(parse_options(&args, &["url"], &[], 2).is_err());
    }
}
