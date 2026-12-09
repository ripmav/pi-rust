//! E5S12 slice B: the `pi-rust auth logout|check|print-api-key|print-
//! bearer-token` subcommands (upstream `cli/auth-command.ts`,
//! `cli/auth-check.ts`, `cli/auth-logout.ts`, `cli/credential-print.ts`).
//!
//! The auth.json shape is preserved (`auth.rs` / `oauth.rs` own it).
//! Recorded v0 divergences:
//! - provider matching is exact (upstream `findMatchingProviders` fuzzy-
//!   matches provider ids/names);
//! - `print-bearer-token` does NOT refresh an expired OAuth token (the
//!   core refreshes only in its kimi-coding driver build) — an expired
//!   token (or one below `--min-expiry`) is a typed error;
//! - `check --no-refresh` is accepted but a no-op (v0 has no refresh
//!   path here);
//! - credential-printing errors use the pi-rust typed messages (the
//!   upstream `Error: <msg>` shape and exit codes match).

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::auth;
use crate::oauth;

/// The agent dir the same way `auth login` resolves it (flag > env >
/// ~/.pi/agent).
fn agent_dir() -> PathBuf {
    crate::config::resolve_agent_dir(
        None,
        std::env::var("PI_CODING_AGENT_DIR").ok().as_deref(),
        &std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(".")),
    )
}

/// Reads auth.json as an object; a missing file is `{}`, a malformed one
/// a typed error (the commands report it like upstream's read failure).
fn read_auth(agent_dir: &Path) -> Result<Value> {
    let path = agent_dir.join("auth.json");
    if !path.exists() {
        return Ok(json!({}));
    }
    let raw =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let data: Value =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    anyhow::ensure!(
        data.is_object(),
        "{}: root is not an object",
        path.display()
    );
    Ok(data)
}

/// The stored provider ids (sorted), for the logout "Unknown provider"
/// hint (upstream `Stored credentials: <ids or none>`).
fn stored_provider_ids(data: &Value) -> Vec<String> {
    let mut ids: Vec<String> = data
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    ids.sort();
    ids
}

/// Is `provider` a provider the runtime knows (upstream
/// `modelRuntime.getProvider(provider)` non-null)? v0: a stored
/// credential, a built-in, a bundled-catalog provider, or a
/// models.json provider.
fn known_provider(agent_dir: &Path, provider: &str) -> bool {
    if crate::provider::is_builtin_provider(provider) {
        return true;
    }
    if crate::registry::ModelRegistry::bundled()
        .providers()
        .contains(&provider)
    {
        return true;
    }
    match crate::models_json::load(agent_dir) {
        Ok(mj) => mj.provider(provider).is_some(),
        Err(_) => false,
    }
}

/// Resolves a `--model` reference (with optional `provider/` prefix) to
/// its provider (bundled catalog; v0: no models.json/plugin models —
/// they need their own credentials path). `None` = not found.
fn resolve_model_provider(model: &str) -> Option<String> {
    let registry = crate::registry::ModelRegistry::bundled();
    if let Some((prov, id)) = model.split_once('/') {
        return registry.resolve(prov, id).map(|m| m.provider.clone());
    }
    registry
        .all_models()
        .find(|m| m.id == model)
        .map(|m| m.provider.clone())
}

/// The parsed `--provider`/`--model` (+ the check/print flags) of an auth
/// subcommand (upstream parseAuthCommand + validateAuthCommandArgs).
#[derive(Debug)]
struct AuthCmdArgs {
    provider: Option<String>,
    model: Option<String>,
    json: bool,
    credentials: bool,
    no_refresh: bool,
    min_expiry_ms: Option<u64>,
}

/// An auth-arg failure, tagged with the upstream phase that produced it
/// (main.ts:189-204): a parse failure (unknown `--flag`, wrong-kind or
/// malformed `--min-expiry`) exits 1; a validate failure (missing
/// `--provider`/`--model`, positional junk, a single-dash parseArgs
/// diagnostic) exits 2 for check.
#[derive(Debug)]
enum AuthArgError {
    Parse(String),
    Validate(String),
}

impl std::fmt::Display for AuthArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(m) | Self::Validate(m) => f.write_str(m),
        }
    }
}

/// Parses the args after the subcommand name. `Err` = the upstream
/// AuthCommandError (printed as `Error: <msg>`, exit per phase).
fn parse_auth_args(kind: &str, args: &[String]) -> std::result::Result<AuthCmdArgs, AuthArgError> {
    let mut out = AuthCmdArgs {
        provider: None,
        model: None,
        json: false,
        credentials: false,
        no_refresh: false,
        min_expiry_ms: None,
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--provider" | "--model" => {
                // NOTE (deviation kept from base): upstream cli/args.ts
                // sends a trailing flag to unknownFlags (exit 1);
                // pi-rust keeps the base validate-phase "requires a
                // value" error (exit 2).
                let value = match args.get(i + 1) {
                    Some(v) => v.clone(),
                    None => return Err(AuthArgError::Validate(format!("{arg} requires a value"))),
                };
                // Upstream validateAuthCommandArgs: `args.provider?.trim()
                // || undefined` — an empty value counts as absent (a bare
                // `--provider ""` is the "require" usage error).
                let value = value.trim().to_string();
                let slot = (!value.is_empty()).then_some(value);
                if arg == "--provider" {
                    out.provider = slot;
                } else {
                    out.model = slot;
                }
                i += 2;
            }
            "--min-expiry" => {
                if kind != "bearer_token" {
                    return Err(AuthArgError::Parse(
                        "--min-expiry is only supported by print-bearer-token".into(),
                    ));
                }
                let value = match args.get(i + 1) {
                    Some(v) => v.clone(),
                    None => {
                        return Err(AuthArgError::Parse(
                            "--min-expiry requires a value".to_string(),
                        ))
                    }
                };
                // Upstream: ^(\d+)(ms|s|m|h)$/iu — split at the first
                // non-digit (NOT split_once: it consumes the delimiter);
                // the unit is case-insensitive (30M/1H/500MS work).
                let cut = value
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(value.len());
                let (num, unit) = value.split_at(cut);
                let bad_duration = || {
                    AuthArgError::Parse(
                        "--min-expiry must use a duration such as 30m or 1h".to_string(),
                    )
                };
                if num.is_empty() {
                    return Err(bad_duration());
                }
                let mult = match unit.to_ascii_lowercase().as_str() {
                    "ms" => 1,
                    "s" => 1_000,
                    "m" => 60_000,
                    "h" => 3_600_000,
                    _ => return Err(bad_duration()),
                };
                let amount: u64 = num.parse().map_err(|_| bad_duration())?;
                out.min_expiry_ms = Some(amount.saturating_mul(mult));
                i += 2;
            }
            "--json" | "--credentials" | "--no-refresh" => {
                if kind != "check" {
                    return Err(AuthArgError::Parse(format!(
                        "{arg} is only supported by auth check"
                    )));
                }
                match arg {
                    "--json" => out.json = true,
                    "--credentials" => out.credentials = true,
                    _ => out.no_refresh = true,
                }
                i += 1;
            }
            // Upstream cli/args.ts:83-91: `--` ends option parsing —
            // skip it and the remaining args become positional (which
            // validateAuthCommandArgs rejects as junk); a bare trailing
            // `--` simply ends the flags.
            "--" => {
                if i + 1 < args.len() {
                    return Err(AuthArgError::Validate(
                        "Auth commands only accept --provider and --model".to_string(),
                    ));
                }
                break;
            }
            other if other.starts_with('-') => {
                let msg = format!(
                    "Unknown option {other} for \"{}\".",
                    match kind {
                        "check" => "auth check",
                        "api_key" => "auth print-api-key",
                        _ => "auth print-bearer-token",
                    }
                );
                // Upstream cli/args.ts splits two ways: `--xyz` →
                // unknownFlags → the parse-phase exit 1 (main.ts, before
                // the try); a single-dash `-z` → a parseArgs diagnostic
                // thrown inside the try → the outer catch →
                // `check ? 2 : 1` — the validate tag.
                if other.starts_with("--") {
                    return Err(AuthArgError::Parse(msg));
                }
                return Err(AuthArgError::Validate(msg));
            }
            _ => {
                return Err(AuthArgError::Validate(
                    "Auth commands only accept --provider and --model".to_string(),
                ));
            }
        }
    }
    if out.provider.is_none() && out.model.is_none() {
        return Err(AuthArgError::Validate(if kind == "check" {
            "Auth checks require --provider <provider> or --model <model>".into()
        } else {
            "Credential printing requires --provider <provider> or --model <model>".into()
        }));
    }
    Ok(out)
}

/// The resolved provider for an auth command (upstream: `--provider`
/// as-is; `--model` resolved through the model registry). `Err(msg)` =
/// the AuthCommandError.
fn resolve_provider(args: &AuthCmdArgs) -> std::result::Result<String, String> {
    // parse_auth_args already trimmed and dropped empty values (the
    // upstream validate semantics).
    if let Some(p) = &args.provider {
        return Ok(p.clone());
    }
    let model = args.model.as_deref().unwrap();
    resolve_model_provider(model).ok_or_else(|| {
        format!("Model \"{model}\" not found. Use --list-models to see available models.")
    })
}

/// `pi-rust auth logout <provider>` (upstream auth-logout.ts): removes
/// the stored credential; env vars and models.json stay. Exit 0 when
/// nothing is stored (safe to repeat), 1 for usage/unknown provider.
pub fn logout(args: &[String]) -> i32 {
    let args: Vec<String> = args
        .iter()
        .filter(|a| a.as_str() != "--offline")
        .cloned()
        .collect();
    let [provider] = args.as_slice() else {
        eprintln!("Usage: pi-rust auth logout <provider>");
        return 1;
    };
    if provider.starts_with('-') {
        eprintln!("Usage: pi-rust auth logout <provider>");
        return 1;
    }
    let agent_dir = agent_dir();
    let data = match read_auth(&agent_dir) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("Could not read stored credentials: {e:#}");
            return 1;
        }
    };
    let has_stored = data.get(provider).is_some();
    if !has_stored && !known_provider(&agent_dir, provider) {
        eprintln!("Unknown provider \"{provider}\".");
        let ids = stored_provider_ids(&data);
        eprintln!(
            "Stored credentials: {}",
            if ids.is_empty() {
                "none".to_string()
            } else {
                ids.join(", ")
            }
        );
        return 1;
    }
    if !has_stored {
        println!(
            "No stored credentials for {provider}. Environment variables and models.json config are unchanged."
        );
        return 0;
    }
    let cred_type = data
        .get(provider)
        .and_then(|c| c.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("api_key")
        .to_string();
    // Remove the entry, keep the others (read-modify-write; auth.rs owns
    // the file conventions — a plain rewrite here preserves everything
    // else byte-value-wise).
    let mut data = data;
    data.as_object_mut()
        .expect("auth.json root checked above")
        .remove(provider);
    let path = agent_dir.join("auth.json");
    if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(&data).unwrap()) {
        eprintln!("Logout failed: {e}");
        return 1;
    }
    if cred_type == "oauth" {
        println!("Logged out of {provider}.");
    } else {
        println!(
            "Removed stored API key for {provider}. Environment variables and models.json config are unchanged."
        );
    }
    0
}

/// `pi-rust auth check [--provider X | --model Y] [--json] [--credentials]
/// [--no-refresh]` (upstream auth-check.ts + main.ts): prints
/// `ready`/`not_ready`/`invalid`, exit 0/1/2.
pub fn check(args: &[String]) -> i32 {
    // Upstream splits two phases (main.ts:189-204): a parse failure
    // (unknown option, wrong-kind/malformed --min-expiry) exits 1, while
    // validateAuthCommandArgs failures (missing --provider/--model,
    // positional junk) fall into the outer catch → exit 2 for check.
    let parsed = match parse_auth_args("check", args) {
        Ok(p) => p,
        Err(AuthArgError::Parse(msg)) => {
            eprintln!("Error: {msg}");
            return 1;
        }
        Err(AuthArgError::Validate(msg)) => {
            eprintln!("Error: {msg}");
            return 2;
        }
    };
    let agent_dir = agent_dir();
    // Upstream main.ts: provider resolution runs in the INNER try
    // (checkProviderAuth throws AuthCommandError); a resolution failure
    // is the invalid check result on stdout (exit 2) — the `Error: <msg>`
    // line above only covers validateAuthCommandArgs failures. The JSON
    // provider is --provider ?? --model (upstream
    // `requestedAuth.provider ?? requestedAuth.model`).
    let raw_provider = parsed
        .provider
        .clone()
        .or_else(|| parsed.model.clone())
        .expect("parse_auth_args requires one of --provider/--model");
    let provider = match resolve_provider(&parsed) {
        Ok(p) => p,
        Err(_) => {
            let value =
                json!({"status":"invalid","provider":raw_provider,"reason":"invalid_state"});
            if parsed.json {
                println!("{value}");
            } else {
                println!("invalid");
            }
            return 2;
        }
    };
    let result = (|| -> Result<Value> {
        // A malformed auth.json is the invalid state (upstream: the read
        // failure lands in the catch → invalid/invalid_state).
        let data = read_auth(&agent_dir)?;
        if !known_provider(&agent_dir, &provider) {
            return Ok(
                json!({"status":"not_ready","provider":provider,"reason":"provider_not_found"}),
            );
        }
        let cred = data.get(&provider);
        let cred_type = cred.and_then(|c| c.get("type")).and_then(Value::as_str);
        let (ready, auth_type) = match cred_type {
            Some("api_key") | Some("oauth") => (true, Some(cred_type.unwrap())),
            Some(other) => {
                return Ok(
                    json!({"status":"invalid","provider":provider,"reason":"invalid_state","detail":format!("unknown credential type {other}")}),
                );
            }
            // No stored credential: the ambient env var counts (the
            // resolution order — stored owns the provider, env is the
            // fallback — and logout leaves env untouched).
            None => match auth::env_var_for(&provider) {
                Some(env) if std::env::var(env).is_ok() => (true, Some("api_key")),
                _ => (false, None),
            },
        };
        if !ready {
            return Ok(
                json!({"status":"not_ready","provider":provider,"reason":"credentials_not_configured"}),
            );
        }
        let mut out = json!({"status":"ready","provider":provider,"authType":auth_type});
        if parsed.credentials {
            // Upstream: the resolved credential when ready; a failed
            // resolution degrades to not_ready/credential_not_available.
            match credential_value(&agent_dir, &provider, auth_type.unwrap()) {
                Some(v) => {
                    out["credentials"] = json!(v);
                }
                None => {
                    return Ok(
                        json!({"status":"not_ready","provider":provider,"reason":"credential_not_available"}),
                    );
                }
            }
        }
        Ok(out)
    })();
    let value = match result {
        Ok(v) => v,
        // Upstream: a read/resolution failure is invalid/invalid_state;
        // AuthCheckResult carries no extra keys (no "error" key).
        Err(_) => json!({"status":"invalid","provider":provider,"reason":"invalid_state"}),
    };
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("invalid");
    if parsed.json {
        println!("{}", value);
    } else if let Some(cred) = value.get("credentials").and_then(Value::as_str) {
        println!("{cred}");
    } else {
        println!("{status}");
    }
    match status {
        "ready" => 0,
        "not_ready" => 1,
        _ => 2,
    }
}

/// The credential value for `--credentials`/print (api key or the stored
/// OAuth access token); `None` = not resolvable.
fn credential_value(agent_dir: &Path, provider: &str, auth_type: &str) -> Option<String> {
    match auth_type {
        "oauth" => oauth::stored(agent_dir, provider)
            .ok()
            .flatten()
            .map(|c| c.access),
        _ => auth::resolve_api_key(provider, agent_dir).ok(),
    }
}

/// `pi-rust auth print-api-key [--provider X | --model Y]` (upstream
/// credential-print.ts): the resolved API key + newline on stdout.
pub fn print_api_key(args: &[String]) -> i32 {
    print_credential(args, "api_key")
}

/// `pi-rust auth print-bearer-token [--provider X | --model Y]
/// [--min-expiry <dur>]` (upstream credential-print.ts): a resolved
/// OAuth bearer token + newline on stdout.
pub fn print_bearer_token(args: &[String]) -> i32 {
    print_credential(args, "bearer_token")
}

fn print_credential(args: &[String], kind: &str) -> i32 {
    let parsed = match parse_auth_args(kind, args) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("Error: {msg}");
            return 1;
        }
    };
    let agent_dir = agent_dir();
    let outcome = (|| -> Result<String> {
        let provider = resolve_provider(&parsed).map_err(anyhow::Error::msg)?;
        let data = read_auth(&agent_dir)?;
        let cred_type = data
            .get(&provider)
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str);
        if kind == "api_key" {
            if cred_type == Some("oauth") {
                anyhow::bail!("Provider \"{provider}\" is configured with OAuth, not an API key");
            }
            // Stored api_key or the ambient env var (stored owns the
            // provider; resolve_api_key is the upstream resolution).
            return auth::resolve_api_key(&provider, &agent_dir);
        }
        // bearer_token: the stored OAuth credential only.
        let cred = oauth::stored(&agent_dir, &provider)?.ok_or_else(|| {
            anyhow::anyhow!("Provider \"{provider}\" is not configured with an OAuth bearer token")
        })?;
        // v0: no refresh here (the core refreshes kimi-coding in its
        // driver build) — an expired token (or one below --min-expiry)
        // is a typed error.
        let now = crate::session::now_ms() as i64;
        if below_min_expiry(
            cred.expires,
            now,
            parsed.min_expiry_ms.unwrap_or(30 * 60_000),
        ) {
            anyhow::bail!(
                "the OAuth bearer token for {provider} expires in under the requested minimum lifetime (v0: print does not refresh — re-login with `pi-rust auth login {provider}`)"
            );
        }
        Ok(cred.access)
    })();
    match outcome {
        Ok(value) => {
            // Upstream: `process.stdout.write(`${credential}\n`)`.
            println!("{value}");
            0
        }
        Err(e) => {
            eprintln!("Error: {e:#}");
            1
        }
    }
}

/// The v0 minimum-lifetime rule: reject when less than `min` ms of the
/// token's lifetime is left. `saturating_sub` (not `now + min`) keeps the
/// compare overflow-free — a huge `--min-expiry` must reject, not wrap.
fn below_min_expiry(expires: i64, now: i64, min: u64) -> bool {
    let min = i64::try_from(min).unwrap_or(i64::MAX);
    expires.saturating_sub(now) <= min
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_expiry_compare_never_overflows() {
        let now = 1_700_000_000_000;
        // A far-future token passes a sane minimum ...
        assert!(!below_min_expiry(now + 86_400_000, now, 30 * 60_000));
        // ... and the exact boundary (lifetime == min) rejects, as does an
        // already-expired token (the pre-fix `>=` semantics).
        assert!(below_min_expiry(now + 30 * 60_000, now, 30 * 60_000));
        assert!(below_min_expiry(now - 1, now, 30 * 60_000));
        // 3e12 h and 5.184e15 h multiply past i64::MAX: the old `now + min`
        // wrapped negative and printed the token.
        for huge in [3_000_000_000_000u64, 5_184_000_000_000_000, u64::MAX] {
            assert!(
                below_min_expiry(i64::MAX, now, huge.saturating_mul(3_600_000)),
                "{huge}h must reject"
            );
        }
    }

    #[test]
    fn min_expiry_parsing_matches_upstream() {
        let ok = |v: &str| {
            parse_auth_args(
                "bearer_token",
                &[
                    "--provider".into(),
                    "openai".into(),
                    "--min-expiry".into(),
                    v.into(),
                ],
            )
            .ok()
        };
        assert_eq!(ok("30m").unwrap().min_expiry_ms, Some(30 * 60_000));
        assert_eq!(ok("1h").unwrap().min_expiry_ms, Some(3_600_000));
        assert_eq!(ok("500ms").unwrap().min_expiry_ms, Some(500));
        assert_eq!(ok("90s").unwrap().min_expiry_ms, Some(90_000));
        // The upstream regex is case-insensitive (`/iu`).
        assert_eq!(ok("30M").unwrap().min_expiry_ms, Some(30 * 60_000));
        assert_eq!(ok("1H").unwrap().min_expiry_ms, Some(3_600_000));
        assert_eq!(ok("500MS").unwrap().min_expiry_ms, Some(500));
        for bad in ["30", "m", "30x", ""] {
            assert!(
                parse_auth_args(
                    "bearer_token",
                    &[
                        "--provider".into(),
                        "openai".into(),
                        "--min-expiry".into(),
                        bad.into()
                    ],
                )
                .is_err(),
                "'{bad}' must be rejected"
            );
        }
        // --min-expiry belongs to print-bearer-token only.
        assert!(parse_auth_args("check", &["--min-expiry".into(), "30m".into()]).is_err());
        assert!(parse_auth_args("api_key", &["--min-expiry".into(), "30m".into()]).is_err());
    }

    #[test]
    fn check_flags_rejected_outside_check() {
        for flag in ["--json", "--credentials", "--no-refresh"] {
            assert!(
                parse_auth_args("api_key", &[flag.into()]).is_err(),
                "{flag}"
            );
            assert!(
                parse_auth_args("bearer_token", &[flag.into()]).is_err(),
                "{flag}"
            );
        }
    }

    #[test]
    fn provider_or_model_required() {
        assert!(parse_auth_args("check", &[]).is_err());
        assert!(parse_auth_args("api_key", &[]).is_err());
        let p = parse_auth_args("check", &["--provider".into(), "openai".into()]).unwrap();
        assert_eq!(p.provider.as_deref(), Some("openai"));
        // Positional junk is rejected (upstream: only --provider/--model).
        assert!(parse_auth_args("check", &["openai".into()]).is_err());
        // Upstream validate trims: an empty value counts as absent.
        let err = parse_auth_args("check", &["--provider".into(), "  ".into()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("require --provider"), "{err}");
        let p = parse_auth_args(
            "check",
            &[
                "--provider".into(),
                "".into(),
                "--model".into(),
                "openai/gpt-5.1".into(),
            ],
        )
        .unwrap();
        assert_eq!(p.provider, None);
        assert_eq!(p.model.as_deref(), Some("openai/gpt-5.1"));
    }

    #[test]
    fn model_resolves_to_its_provider() {
        assert_eq!(
            resolve_model_provider("openai/gpt-5.1").as_deref(),
            Some("openai")
        );
        assert!(resolve_model_provider("no-such/model-xyz").is_none());
        assert!(resolve_model_provider("no-such-model-xyz").is_none());
    }
}
