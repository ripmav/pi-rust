//! `pi-rust auth login <provider> [--api-key] [--no-browser]` (WP-1007).
//!
//! `kimi-coding` account login is CORE-NATIVE (E3S4/WP-1404): the core
//! performs the pinned upstream's device flow itself (`src/oauth.rs`) — no
//! node helper, works with the sidecar degraded. All other providers (and
//! `kimi-coding --api-key`) run the pinned upstream's terminal login flow
//! UNMODIFIED in `sidecar/auth-login.mjs` (`ModelRuntime.create` +
//! `runAuthLogin`); the core owns the user's TTY and relays
//! prompts/notifications over NDJSON.
//! Key material only arrives as prompt answers and is never logged (the
//! WP-904 redaction rule).

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

const AUTH_USAGE: &str = "usage: pi-rust auth login <provider> [--api-key] [--no-browser]\n\n  --api-key        log in with an API key instead of an account\n  --no-browser     print sign-in URLs instead of opening a browser\n";

/// The `pi-rust auth` help block (upstream `printAuthCommandHelp`,
/// pi-rust names): `pi auth` / `pi auth help` / `--help` print it, exit 0.
pub const AUTH_HELP: &str = "Usage:
  pi-rust auth login <provider> [--api-key] [--no-browser]
  pi-rust auth logout <provider>
  pi-rust auth print-api-key [--provider <provider>] [--model <model>]
  pi-rust auth print-bearer-token [--provider <provider>] [--model <model>] [--min-expiry <duration>]
  pi-rust auth check [--provider <provider>] [--model <model>] [--json] [--credentials] [--no-refresh]

Log in to and out of model providers, print their credentials for external clients, or check that they are ready.
Credentials are stored in ~/.pi/agent/auth.json.

Commands:
  login <provider>        Sign in with an account in the browser, or save an API key, then exit
  logout <provider>       Remove the stored credentials; environment variables and models.json stay
  print-api-key           Print the resolved API key
  print-bearer-token      Print a resolved OAuth bearer token (v0: no refresh — re-login when expired)
  check                   Print ready, not_ready, or invalid; exit with 0, 1, or 2

Options for print-api-key, print-bearer-token, and check (at least one is required):
  --provider <provider>   Resolve credentials for a provider
  --model <model>         Resolve credentials from a model

Options for login:
  --api-key               Save an API key instead of signing in with an account
  --no-browser            Do not open a browser; use another sign-in method, e.g. device code

Other options:
  --min-expiry <duration> Minimum remaining token lifetime for print-bearer-token, e.g. 30m or 1h
  --json                  Print the check result as JSON
  --credentials           Emit the credential from check, or include it in JSON output
  --no-refresh            Do not refresh expired OAuth credentials during check (v0: check never refreshes)
";

#[derive(Debug)]
enum AuthEvent {
    Write(String),
    Error(String),
    Prompt {
        id: String,
        secret: bool,
        message: String,
    },
    OpenUrl(String),
    Exit(i32),
}

/// Entry point for `pi-rust auth ...` (args after the `auth` word).
pub async fn run(
    args: &[String],
    cwd: &Path,
    find_sidecar: &dyn Fn(&Path) -> Result<PathBuf, String>,
) -> i32 {
    // Upstream runAuthCommand order: the help check first (`pi auth`,
    // `pi auth help`, `--help`/`-h` anywhere), then login/logout (the
    // positional-provider commands; `--offline` is filtered before the
    // dispatch), then the check/print subcommands via parseAuthCommand.
    let help =
        args.is_empty() || args[0] == "help" || args.iter().any(|a| a == "--help" || a == "-h");
    if help {
        print!("{AUTH_HELP}");
        return 0;
    }
    let rest: Vec<String> = args
        .iter()
        .filter(|a| a.as_str() != "--offline")
        .cloned()
        .collect();
    let kind = rest.first().map(String::as_str).unwrap_or_default();
    match kind {
        "login" => run_login(&rest[1..], cwd, find_sidecar).await,
        "logout" => crate::auth_cli::logout(&rest[1..]),
        "check" => crate::auth_cli::check(&rest[1..]),
        "print-api-key" => crate::auth_cli::print_api_key(&rest[1..]),
        "print-bearer-token" => crate::auth_cli::print_bearer_token(&rest[1..]),
        other => {
            eprintln!(
                "Error: Unknown auth command \"{other}\". Use \"pi-rust auth login\", \"pi-rust auth logout\", \"pi-rust auth print-api-key\", \"pi-rust auth print-bearer-token\", or \"pi-rust auth check\"."
            );
            1
        }
    }
}

/// The `auth login` flow (WP-1007; args after the `login` word).
async fn run_login(
    rest: &[String],
    cwd: &Path,
    find_sidecar: &dyn Fn(&Path) -> Result<PathBuf, String>,
) -> i32 {
    // Mirror upstream parseLoginRequest: one provider, then flags.
    let mut provider = String::new();
    let mut api_key = false;
    let mut no_browser = false;
    for arg in rest {
        if arg == "--api-key" {
            api_key = true;
        } else if arg == "--no-browser" {
            no_browser = true;
        } else if arg.starts_with('-') || !provider.is_empty() {
            eprint!("{AUTH_USAGE}");
            return 1;
        } else {
            provider = arg.clone();
        }
    }
    if provider.is_empty() {
        eprint!("{AUTH_USAGE}");
        return 1;
    }
    if api_key && no_browser {
        eprintln!("error: --no-browser only applies to account sign-in; omit it with --api-key.");
        return 1;
    }

    let agent_dir = crate::config::resolve_agent_dir(
        None,
        std::env::var("PI_CODING_AGENT_DIR").ok().as_deref(),
        &std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(".")),
    );

    // E4S1/WP-1501: a provider plugin — the core drives the login (the
    // plugin performs the protocol and returns the credential material;
    // the core owns the UX and the auth.json write — the plugin never
    // touches the store). Account flow: headless-safe (URL printed,
    // --no-browser skips the browser). --api-key: core-native prompt +
    // api_key credential (needs a TTY like every prompt flow).
    {
        let plugins = crate::provider::plugin::PluginSet::load(&agent_dir);
        if let Some(pl) = plugins.provider(&provider).cloned() {
            if api_key {
                if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                    eprintln!("\"pi-rust auth login <provider>\" requires an interactive terminal");
                    return 1;
                }
                let key = read_secret_line("API key: ");
                if key.trim().is_empty() {
                    eprintln!("error: empty API key");
                    return 1;
                }
                if let Err(e) = crate::auth::save_credential(
                    &agent_dir,
                    &provider,
                    &serde_json::json!({ "type": "api_key", "key": key }),
                ) {
                    eprintln!("fatal: {e:#}");
                    return 1;
                }
                println!(
                    "Logged in to {provider}. Credentials saved to {}",
                    agent_dir.join("auth.json").display()
                );
                return 0;
            }
            return plugin_account_login(&pl, &agent_dir, no_browser).await;
        }
    }

    // Upstream requires an interactive terminal for login prompts.
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!("\"pi-rust auth login <provider>\" requires an interactive terminal");
        return 1;
    }

    // E3S4/WP-1404: the kimi-coding account login is core-native — the core
    // performs the upstream device flow itself (no node helper; works with
    // the sidecar degraded). --api-key stays on the helper path (upstream
    // flow, all providers).
    if provider == crate::oauth::KIMI_CODING && !api_key {
        if let Err(e) = crate::config::ensure_agent_dir(&agent_dir) {
            eprintln!("fatal: {e}");
            return 1;
        }
        return match crate::oauth::kimi_device_login(&agent_dir, !no_browser).await {
            Ok(()) => {
                println!(
                    "Logged in to Kimi For Coding. Credentials saved to {}",
                    agent_dir.join("auth.json").display()
                );
                0
            }
            Err(e) if e.to_string() == "Login cancelled" => {
                eprintln!("Login cancelled.");
                1
            }
            Err(e) => {
                eprintln!("Failed to log in to Kimi For Coding: {e}");
                1
            }
        };
    }

    let sidecar = match find_sidecar(cwd) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("fatal: {e}");
            return 1;
        }
    };
    let auth_script = sidecar
        .parent()
        .map(|d| d.join("auth-login.mjs"))
        .unwrap_or_else(|| sidecar.clone());
    if let Err(e) = crate::config::ensure_agent_dir(&agent_dir) {
        eprintln!("fatal: {e}");
        return 1;
    }

    let node = std::env::var("PI_RUST_NODE").unwrap_or_else(|_| "node".into());
    let mut cmd = Command::new(node);
    cmd.arg(&auth_script)
        .arg("--agent-dir")
        .arg(&agent_dir)
        .arg(&provider)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if api_key {
        cmd.arg("--api-key");
    }
    if no_browser {
        cmd.arg("--no-browser");
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("fatal: starting the auth login helper failed: {e}");
            return 1;
        }
    };

    // Reader thread: child stdout lines -> events.
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel::<Result<AuthEvent, String>>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stdout).lines() {
            let line = match line {
                Ok(l) => l,
                Err(e) => {
                    let _ = tx.send(Err(format!("reading the auth login helper failed: {e}")));
                    return;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let v: serde_json::Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx.send(Err(format!("malformed auth login line: {e}")));
                    return;
                }
            };
            let t = v
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let ev = match t {
                "write" => AuthEvent::Write(
                    v.get("line")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
                "error" => AuthEvent::Error(
                    v.get("line")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
                "prompt" => AuthEvent::Prompt {
                    id: v
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    secret: v.get("kind").and_then(serde_json::Value::as_str) == Some("secret"),
                    message: v
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                },
                "open_url" => AuthEvent::OpenUrl(
                    v.get("url")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
                "exit" => AuthEvent::Exit(
                    v.get("code")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(1) as i32,
                ),
                other => {
                    let _ = tx.send(Err(format!("unknown auth login event type: {other}")));
                    return;
                }
            };
            if tx.send(Ok(ev)).is_err() {
                return; // main loop left
            }
        }
    });

    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut code = 1;
    for res in rx {
        let ev = match res {
            Ok(ev) => ev,
            Err(e) => {
                eprintln!("fatal: {e}");
                break;
            }
        };
        match ev {
            AuthEvent::Write(line) => println!("{line}"),
            AuthEvent::Error(line) => eprintln!("{line}"),
            AuthEvent::OpenUrl(url) => {
                // Best effort: the URL is already printed by the flow's own
                // notify; opening a browser is a convenience (upstream does).
                open_browser(&url);
            }
            AuthEvent::Prompt {
                id,
                secret,
                message,
            } => {
                let answer = if secret {
                    read_secret_line(&message)
                } else {
                    print!("{message}");
                    let _ = std::io::stdout().flush();
                    let mut buf = String::new();
                    match std::io::stdin().read_line(&mut buf) {
                        Ok(_) => buf,
                        Err(_) => String::new(),
                    }
                    .trim_end_matches(['\r', '\n'])
                    .to_string()
                };
                let _ = writeln!(
                    stdin,
                    "{{\"id\":\"{id}\",\"answer\":{}}}",
                    serde_json::json!(answer)
                );
                let _ = stdin.flush();
            }
            AuthEvent::Exit(c) => {
                code = c;
                break;
            }
        }
    }
    let _ = child.wait();
    code
}

/// Read one line without echoing (raw mode turns off ICANON+ECHO, the same
/// semantics as Node's `setRawMode` in the upstream secret reader). Ctrl+C
/// aborts the line (empty answer).
/// E4S1: the core-driven plugin login handshake. The core owns the UX
/// (URL printed, browser opened) and the auth.json write; the plugin
/// performs the protocol and returns the credential material. Headless-
/// safe (no prompts); the URL is printed once, the handshake polled at
/// 500 ms, 15-minute timeout (the upstream device-flow budget).
async fn plugin_account_login(
    pl: &crate::provider::plugin::LoadedPlugin,
    agent_dir: &Path,
    no_browser: bool,
) -> i32 {
    use std::time::Duration;
    let status = match pl.auth(true, "{}") {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fatal: {e:#}");
            return 1;
        }
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(15 * 60);
    let mut url_printed = false;
    let mut status = status;
    loop {
        match &status {
            crate::provider::plugin::AuthStatus::Pending { url, code } => {
                if !url_printed {
                    if let Some(u) = url {
                        if let Some(c) = code {
                            // Device-code flows: the code is what the user
                            // enters (upstream loginKimiCoding UX).
                            println!("To continue, visit {u} and enter code {c}");
                        } else {
                            println!("Sign in: {u}");
                        }
                        if !no_browser {
                            open_browser(u);
                        }
                    }
                    url_printed = true;
                }
            }
            crate::provider::plugin::AuthStatus::Done { credential } => {
                if let Err(e) = crate::auth::save_credential(agent_dir, &pl.name, credential) {
                    eprintln!("fatal: {e:#}");
                    return 1;
                }
                println!(
                    "Logged in to {}. Credentials saved to {}",
                    pl.name,
                    agent_dir.join("auth.json").display()
                );
                return 0;
            }
            crate::provider::plugin::AuthStatus::Failed { error } => {
                eprintln!("Login failed: {error}");
                return 1;
            }
        }
        if std::time::Instant::now() > deadline {
            eprintln!("Login timed out.");
            return 1;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        status = match pl.auth(false, "{}") {
            Ok(s) => s,
            Err(e) => {
                eprintln!("fatal: {e:#}");
                return 1;
            }
        };
    }
}

fn read_secret_line(message: &str) -> String {
    // Raw mode must be on BEFORE the prompt is shown: the terminal echoes
    // input that arrives while ECHO is still on (the caller can type as
    // soon as the prompt appears — a prompt-first order leaks the secret
    // on the first bytes, observed on macOS).
    let mut raw = false;
    if crossterm::terminal::enable_raw_mode().is_ok() {
        raw = true;
    }
    print!("{message}");
    let _ = std::io::stdout().flush();
    let mut value = String::new();
    let mut stdin = std::io::stdin();
    let mut byte = [0u8; 1];
    let mut csi = 0u8; // 0 = normal, remaining bytes of an escape sequence
    loop {
        match stdin.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                let b = byte[0];
                if csi > 0 {
                    // CSI ends at a final byte 0x40..=0x7E.
                    if (0x40..=0x7E).contains(&b) {
                        csi = 0;
                    }
                    continue;
                }
                match b {
                    b'\r' | b'\n' => break,
                    0x03 => {
                        // Ctrl+C: cancel the line.
                        value.clear();
                        break;
                    }
                    0x7f | 0x08 => {
                        value.pop();
                    }
                    0x1b => {
                        csi = 2; // at least ESC + one more byte
                    }
                    b if b >= 0x20 => {
                        value.push(b as char);
                    }
                    _ => {}
                }
            }
            Err(_) => break,
        }
    }
    if raw {
        let _ = crossterm::terminal::disable_raw_mode();
    }
    println!();
    value
}

pub fn open_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "cmd"
    } else {
        "xdg-open"
    };
    let mut cmd = Command::new(opener);
    if cfg!(target_os = "windows") {
        cmd.args(["/C", "start", "", url]);
    } else {
        cmd.arg(url);
    }
    let _ = cmd.spawn(); // best effort; the URL is already visible
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn login_arg_parsing_rejects_bad_shapes() {
        // E5S12 slice B: bare `pi auth` / `auth help` is the help block
        // (upstream isAuthCommandHelp, exit 0); the login arg-parse layer
        // still exits before any TTY/spawn work.
        assert_eq!(
            run(&[], Path::new("/tmp"), &|_| Err("no sidecar".into())).await,
            0
        );
        assert_eq!(
            run(&["help".into()], Path::new("/tmp"), &|_| Err(
                "no sidecar".into()
            ))
            .await,
            0
        );
        assert_eq!(
            run(&["bogus".into()], Path::new("/tmp"), &|_| Err(
                "no sidecar".into()
            ))
            .await,
            1
        );
        // No provider -> usage, exit 1.
        assert_eq!(
            run(&["login".into()], Path::new("/tmp"), &|_| Err(
                "no sidecar".into()
            ))
            .await,
            1
        );
        assert_eq!(
            run(
                &[
                    "login".into(),
                    "xai".into(),
                    "--api-key".into(),
                    "--no-browser".into()
                ],
                Path::new("/tmp"),
                &|_| Err("no sidecar".into())
            )
            .await,
            1
        );
    }
}
