//! Real model provider drivers (OpenAI-compatible, Anthropic).
//! The `ModelDriver` seam keeps the agent loop provider-agnostic; the bridge
//! and sidecar never see provider details. Credentials come from the caller
//! (env vars at the CLI layer) — never from config files.
pub mod anthropic;
pub mod bedrock;
pub mod compat;
pub mod google;
pub mod images;
pub mod llama;
pub mod mistral;
pub mod openai;
pub mod plugin;
pub mod responses;
pub mod system_one;

pub use anthropic::AnthropicDriver;
pub use compat::Compat;
pub use openai::OpenAiDriver;
pub use plugin::PluginDriver;

use crate::model::{AssistantTurn, ModelDriver, StreamDelta};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// A live provider driver shared by the agent loop (cloned per run).
#[derive(Clone, Debug)]
pub enum ProviderDriver {
    OpenAi(Arc<OpenAiDriver>),
    Anthropic(Arc<AnthropicDriver>),
    Google(Arc<google::GoogleDriver>),
    Bedrock(Arc<bedrock::BedrockDriver>),
    /// E5S6 slice c: the Mistral `conversations` wire.
    Mistral(Arc<mistral::MistralDriver>),
    /// E5S6 slice c: the OpenAI Responses wire — the standard `openai-responses`
    /// (opencode/opencode-go gateway models) and the `openai-codex-responses`
    /// codex-backend variant (the `openai-codex` provider; the driver carries
    /// the ChatGPT account id).
    Responses(Arc<responses::ResponsesDriver>),
    /// E5S6 slice c: the TypeSafe System One classifier wire (typesafe
    /// provider + the gateway `typesafe-system-one` models).
    SystemOne(Arc<system_one::SystemOneDriver>),
    /// E4S1: a provider plugin (C ABI vtable cdylib; streams through the
    /// vtable, never the bridge).
    Plugin(Arc<PluginDriver>),
}

impl ProviderDriver {
    /// Forwards `complete` to the wrapped driver; read by the in-crate tests.
    #[allow(dead_code)]
    pub fn complete<'a>(
        &'a self,
        convo: &'a [Value],
        on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Result<AssistantTurn>> + Send + 'a>> {
        match self {
            ProviderDriver::OpenAi(d) => d.complete(convo, on_delta),
            ProviderDriver::Anthropic(d) => d.complete(convo, on_delta),
            ProviderDriver::Google(d) => d.complete(convo, on_delta),
            ProviderDriver::Bedrock(d) => d.complete(convo, on_delta),
            ProviderDriver::Mistral(d) => d.complete(convo, on_delta),
            ProviderDriver::Responses(d) => d.complete(convo, on_delta),
            ProviderDriver::SystemOne(d) => d.complete(convo, on_delta),
            ProviderDriver::Plugin(d) => d.complete(convo, on_delta),
        }
    }

    /// E5S13: push the session id into the drivers that carry session
    /// affinity / prompt-cache key data (OpenAI, Anthropic, Responses).
    /// The other drivers are typed no-ops (no session-affinity wire).
    /// Called at run start and after every driver swap.
    pub fn set_session_id(&self, session_id: Option<&str>) {
        match self {
            ProviderDriver::OpenAi(d) => d.set_session_id(session_id),
            ProviderDriver::Anthropic(d) => d.set_session_id(session_id),
            ProviderDriver::Responses(d) => d.set_session_id(session_id),
            ProviderDriver::Google(_) => {}
            ProviderDriver::Bedrock(_) => {}
            ProviderDriver::Mistral(_) => {}
            ProviderDriver::SystemOne(_) => {}
            ProviderDriver::Plugin(_) => {}
        }
    }

    /// E5S2: push the active thinking level into the bundled drivers (the
    /// driver is an `Arc` — the level travels through a shared slot, set at
    /// model-swap time and on every `set_thinking_level`). Plugin drivers are
    /// a typed no-op: E4S1 plugins own their wire format and take the level
    /// through their own vtable if they support one.
    pub fn set_thinking_level(&self, level: Option<&str>) {
        match self {
            ProviderDriver::OpenAi(d) => d.set_thinking_level(level),
            ProviderDriver::Anthropic(d) => d.set_thinking_level(level),
            ProviderDriver::Google(d) => d.set_thinking_level(level),
            ProviderDriver::Bedrock(d) => d.set_thinking_level(level),
            ProviderDriver::Mistral(d) => d.set_thinking_level(level),
            ProviderDriver::Responses(d) => d.set_thinking_level(level),
            // System One is a classifier wire: no thinking parameters.
            ProviderDriver::SystemOne(_) => {}
            ProviderDriver::Plugin(_) => {}
        }
    }
}

// ── E5S2: thinking-level wire parameters (upstream, pinned) ───────────────

/// The model's thinking metadata, resolved from the bundled catalog entry
/// at driver-build time (the driver is per-model, so the metadata is fixed
/// for the driver's lifetime).
#[derive(Debug, Clone, Default)]
pub struct ThinkingMeta {
    /// The catalog `reasoning` flag — models without it never get thinking
    /// parameters (a typed no-op, not a silently wrong request).
    pub reasoning: bool,
    /// The catalog `thinkingLevelMap` (level → wire value | null).
    pub level_map: Option<Value>,
    /// The catalog `maxTokens` (response ceiling for budget clamping).
    pub max_tokens: Option<u64>,
}

impl ThinkingMeta {
    /// The bundled catalog entry for `provider/model` (all-`None` when the
    /// model is not cataloged — e.g. models.json-only ids: no thinking).
    pub fn for_model(provider: &str, model: &str) -> Self {
        crate::registry::ModelRegistry::bundled()
            .resolve(provider, model)
            .map(|m| Self {
                reasoning: m.reasoning,
                level_map: m.thinking_level_map.clone(),
                max_tokens: m.max_tokens,
            })
            .unwrap_or_default()
    }

    /// `thinkingLevelMap[level]` as a string (`None` = unmapped or null).
    pub fn level(&self, level: &str) -> Option<String> {
        self.level_map
            .as_ref()
            .and_then(|m| m.get(level))
            .and_then(Value::as_str)
            .map(str::to_string)
    }
}

/// Upstream `MIN_ANSWER_TOKENS` (simple-options.ts): the answer room kept
/// free under a shared response ceiling when clamping a thinking budget.
pub const MIN_ANSWER_TOKENS: u64 = 1024;

/// Upstream `DEFAULT_THINKING_BUDGETS` (simple-options.ts). The v0 catalog
/// carries no per-model `thinkingBudgets` (settings-level overrides = E5S13).
const DEFAULT_THINKING_BUDGETS: [(&str, u64); 4] = [
    ("minimal", 1024),
    ("low", 2048),
    ("medium", 8192),
    ("high", 16384),
];

/// Upstream `clampReasoning`: `xhigh`/`max` clamp to `high` for budget and
/// effort lookups (models map the extended levels per-model via
/// `thinkingLevelMap` where they support them).
pub fn clamp_reasoning(level: &str) -> &str {
    match level {
        "xhigh" | "max" => "high",
        other => other,
    }
}

/// Upstream `thinkingBudgetForLevel` with the default budgets.
pub fn thinking_budget(level: &str) -> u64 {
    DEFAULT_THINKING_BUDGETS
        .iter()
        .find(|(l, _)| *l == clamp_reasoning(level))
        .map(|(_, b)| *b)
        .unwrap_or(DEFAULT_THINKING_BUDGETS[3].1)
}

/// Standard OpenAI-completions thinking wire, E5S13: the `thinkingFormat`
/// compat variants (upstream `buildParams` — zai/qwen/deepseek/openrouter/
/// together/baseten/chat-template/qwen-chat-template/string-thinking/
/// ant-ling) on top of the `openai` default (`reasoning_effort`). Returns
/// the body fields to merge (`None` = typed no-op — non-reasoning models).
/// The effort additions gate on `compat.supportsReasoningEffort` (unset =
/// true, the upstream auto-detected default for OpenAI hosts).
pub fn openai_thinking_fields(
    meta: &ThinkingMeta,
    level: Option<&str>,
    compat: &Compat,
) -> Option<Vec<(String, Value)>> {
    if !meta.reasoning {
        return None;
    }
    // E5S13 bug round 1: "off" rides the driver slot as `Some("off")` on
    // every path (`--thinking off`, `defaultThinkingLevel`, RPC/TUI set +
    // cycle) — treat it as `None` so the off wire shape (the `None` arms
    // below) goes out, never an enabled/adaptive thinking field.
    let level = level.filter(|l| *l != "off");
    let effort_ok = compat.supports_reasoning_effort.unwrap_or(true);
    // The mapped effort string for the level (map wins, else identity).
    let mapped_effort = |l: &str| meta.level(l).unwrap_or_else(|| l.to_string());
    // The raw map value for a level (missing vs null distinguished — the
    // `$var`/off branches of the upstream switch depend on it).
    let map_value = |l: &str| meta.level_map.as_ref().and_then(|m| m.get(l)).cloned();
    let out = match compat.thinking_format {
        Some(compat::ThinkingFormat::Zai) => {
            let mut f = vec![(
                "thinking".into(),
                json!({"type": if level.is_some() { "enabled" } else { "disabled" }, "clear_thinking": false}),
            )];
            if let Some(l) = level.filter(|_| effort_ok) {
                f.push(("reasoning_effort".into(), json!(mapped_effort(l))));
            }
            f
        }
        Some(compat::ThinkingFormat::Qwen) => {
            let mut f = vec![("enable_thinking".into(), json!(level.is_some()))];
            if let Some(l) = level.filter(|_| effort_ok) {
                f.push(("reasoning_effort".into(), json!(mapped_effort(l))));
            }
            f
        }
        Some(compat::ThinkingFormat::QwenChatTemplate) => vec![(
            "chat_template_kwargs".into(),
            json!({"enable_thinking": level.is_some(), "preserve_thinking": true}),
        )],
        Some(compat::ThinkingFormat::ChatTemplate) => {
            let budget = level.map(|l| thinking_budget(clamp_reasoning(l)));
            let kwargs =
                chat_template_values(compat.chat_template_kwargs.as_ref(), level, meta, budget)?;
            vec![("chat_template_kwargs".into(), kwargs)]
        }
        Some(compat::ThinkingFormat::Baseten) => {
            let budget = level.map(|l| thinking_budget(clamp_reasoning(l)));
            let mut f = Vec::new();
            if let Some(args) =
                chat_template_values(compat.chat_template_args.as_ref(), level, meta, budget)
            {
                f.push(("chat_template_args".into(), args));
            }
            if effort_ok {
                // Upstream: the requested level's mapping, or the `off`
                // mapping at off level (a string effort only).
                let effort = match level {
                    Some(l) => map_value(l),
                    None => map_value("off"),
                };
                if let Some(Value::String(effort)) = effort {
                    f.push(("reasoning_effort".into(), json!(effort)));
                }
            }
            if f.is_empty() {
                return None;
            }
            f
        }
        Some(compat::ThinkingFormat::Deepseek) => {
            let mut f = Vec::new();
            match level {
                Some(_) => f.push(("thinking".into(), json!({"type": "enabled"}))),
                // No `off` mapping (or no map at all) → disabled; a null
                // `off` omits the field (upstream `off !== null` check).
                None => {
                    if !matches!(map_value("off"), Some(Value::Null)) {
                        f.push(("thinking".into(), json!({"type": "disabled"})));
                    }
                }
            }
            if let Some(l) = level.filter(|_| effort_ok) {
                f.push(("reasoning_effort".into(), json!(mapped_effort(l))));
            }
            f
        }
        Some(compat::ThinkingFormat::Openrouter) => match level {
            Some(l) => vec![("reasoning".into(), json!({"effort": mapped_effort(l)}))],
            None => {
                if matches!(map_value("off"), Some(Value::Null)) {
                    return None;
                }
                let off = map_value("off")
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| "none".to_string());
                vec![("reasoning".into(), json!({"effort": off}))]
            }
        },
        Some(compat::ThinkingFormat::AntLing) => {
            // `reasoning.effort` only when the mapped effort is non-null.
            let l = level?;
            match map_value(l) {
                Some(Value::String(effort)) => {
                    vec![("reasoning".into(), json!({"effort": effort}))]
                }
                _ => return None,
            }
        }
        Some(compat::ThinkingFormat::Together) => {
            let mut f = vec![("reasoning".into(), json!({"enabled": level.is_some()}))];
            if let Some(l) = level.filter(|_| effort_ok) {
                f.push(("reasoning_effort".into(), json!(mapped_effort(l))));
            }
            f
        }
        Some(compat::ThinkingFormat::StringThinking) => {
            let thinking = match level {
                Some(l) => json!(mapped_effort(l)),
                None => {
                    if matches!(map_value("off"), Some(Value::Null)) {
                        return None;
                    }
                    json!(map_value("off")
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_else(|| "none".to_string()))
                }
            };
            vec![("thinking".into(), thinking)]
        }
        // The `openai` default (and no format set): the E5S2 wire.
        _ => match level {
            Some(l) if effort_ok => vec![("reasoning_effort".into(), json!(mapped_effort(l)))],
            None if effort_ok => vec![("reasoning_effort".into(), json!(meta.level("off")?))],
            _ => return None,
        },
    };
    Some(out)
}

/// Upstream `buildChatTemplateValues`/`resolveChatTemplateKwargValue`: the
/// `chat_template_kwargs`/`chat_template_args` objects — literal values pass
/// through, `{"$var": …}` entries resolve to the pi-controlled values
/// (`thinking.enabled` / `thinking.effort` / `thinking.budget`),
/// `omitWhenOff` drops the entry at off level. An all-omitted object is
/// `None` (the field is not sent).
fn chat_template_values(
    values: Option<&Value>,
    level: Option<&str>,
    meta: &ThinkingMeta,
    budget: Option<u64>,
) -> Option<Value> {
    let values = values?.as_object()?;
    let mut out = serde_json::Map::new();
    for (key, value) in values {
        let Some(resolved) = resolve_chat_template_value(value, level, meta, budget) else {
            continue;
        };
        out.insert(key.clone(), resolved);
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn resolve_chat_template_value(
    value: &Value,
    level: Option<&str>,
    meta: &ThinkingMeta,
    budget: Option<u64>,
) -> Option<Value> {
    if !value.is_object() {
        return Some(value.clone()); // literal
    }
    let omit_when_off = value
        .get("omitWhenOff")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if level.is_none() && omit_when_off {
        return None;
    }
    match value.get("$var").and_then(Value::as_str) {
        Some("thinking.enabled") => Some(json!(level.is_some())),
        Some("thinking.budget") => budget.map(|b| json!(b)),
        // `thinking.effort` (and any other `$var` — upstream falls through
        // to the same mapping): the map value for the level, the raw level
        // when unmapped, omitted on a null mapping or at off without a map.
        _ => {
            let mapped = match level {
                Some(l) => meta.level_map.as_ref().and_then(|m| m.get(l)).cloned(),
                None => meta.level_map.as_ref().and_then(|m| m.get("off")).cloned(),
            };
            match mapped {
                None => level.map(|l| json!(l)),
                Some(Value::String(s)) => Some(json!(s)),
                Some(_) => None,
            }
        }
    }
}

/// E5S6 slice c: the Mistral thinking wire (upstream `mistral-conversations`
/// `streamSimple` standard path: models WITH a thinkingLevelMap send
/// `reasoning_effort` (level map, else identity; level off → the map's
/// `off`); other reasoning models send `prompt_mode: "reasoning"`).
/// Returns the body fields to merge (`None` = typed no-op).
pub fn mistral_thinking_fields(
    meta: &ThinkingMeta,
    level: Option<&str>,
) -> Option<Vec<(String, Value)>> {
    if !meta.reasoning {
        return None;
    }
    let map = meta.level_map.as_ref().filter(|m| !m.is_null());
    match level {
        Some(l) => {
            if let Some(m) = map {
                Some(vec![(
                    "reasoning_effort".into(),
                    json!(m.get(l).and_then(Value::as_str).unwrap_or(l)),
                )])
            } else {
                Some(vec![("prompt_mode".into(), json!("reasoning"))])
            }
        }
        None => map.and_then(|m| {
            m.get("off")
                .and_then(Value::as_str)
                .map(|off| vec![("reasoning_effort".into(), json!(off))])
        }),
    }
}

/// Upstream `usesGoogleThinkingLevel` (google-shared.ts) without regexes:
/// Gemini 3(-x) Pro/Flash, Gemini 4+, the `*-latest` flash aliases and the
/// hosted Gemma 4 naming forms take the discrete `thinkingLevel` wire; older
/// Gemini takes `thinkingBudget`.
pub fn uses_google_thinking_level(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    if id == "gemini-flash-latest" || id == "gemini-flash-lite-latest" {
        return true;
    }
    // gemini-3(.x)-(pro|flash)
    if let Some(rest) = id.strip_prefix("gemini-3") {
        let (ver, tail) = match rest.split_once('-') {
            Some((v, t)) => (v, t),
            None => (rest, ""),
        };
        let ver_ok = ver.is_empty()
            || (ver.starts_with('.') && ver[1..].chars().all(|c| c.is_ascii_digit()));
        if ver_ok
            && (tail == "pro"
                || tail.starts_with("pro-")
                || tail == "flash"
                || tail.starts_with("flash-"))
        {
            return true;
        }
    }
    // gemini-N (N >= 4)
    if let Some(rest) = id.strip_prefix("gemini-") {
        if let Some(d) = rest.chars().next().and_then(|c| c.to_digit(10)) {
            if d >= 4 {
                return true;
            }
        }
    }
    // gemma-4-* / gemma4-*
    id.strip_prefix("gemma-4").is_some() || id.strip_prefix("gemma4").is_some()
}

/// Bedrock (Converse) model-classification + thinking wire, ported from
/// `bedrock-converse-stream.ts` (`buildAdditionalModelRequestFields`
/// standard branches; adaptive `block_binding` + the binding-controls beta
/// are E5S13/signature territory — divergence noted in docs/parity).
pub fn bedrock_model_candidates(model_id: &str) -> Vec<String> {
    let lower = model_id.to_ascii_lowercase();
    vec![
        lower.clone(),
        lower
            .chars()
            .map(|c| {
                if c.is_whitespace() || c == '.' || c == '_' || c == ':' {
                    '-'
                } else {
                    c
                }
            })
            .collect(),
    ]
}

/// `supportsAdaptiveThinking` (bedrock-converse-stream.ts): the id list is
/// pinned at the vendored commit.
pub fn supports_adaptive_thinking(model_id: &str) -> bool {
    bedrock_model_candidates(model_id).iter().any(|c| {
        c.contains("opus-4-6")
            || c.contains("opus-4-7")
            || c.contains("opus-4-8")
            || c.contains("opus-5")
            || c.contains("sonnet-4-6")
            || c.contains("sonnet-5")
            || c.contains("haiku-5")
            || c.contains("fable-5")
    })
}

/// `mapThinkingLevelToEffort` (anthropic-messages.ts): the `thinkingLevelMap`
/// wins, then minimal/low → low, medium → medium, everything else high.
pub fn map_thinking_level_to_effort(meta: &ThinkingMeta, level: &str) -> String {
    if let Some(mapped) = meta.level(level) {
        return mapped;
    }
    match level {
        "minimal" | "low" => "low".into(),
        "medium" => "medium".into(),
        _ => "high".into(),
    }
}

/// `OPENAI_GPT_EFFORT` (bedrock-converse-stream.ts): GPT-5.x/6 on Bedrock
/// take a nested `reasoning.effort` and reject `minimal`.
const OPENAI_GPT_EFFORT: [(&str, &str); 6] = [
    ("minimal", "low"),
    ("low", "low"),
    ("medium", "medium"),
    ("high", "high"),
    ("xhigh", "xhigh"),
    ("max", "max"),
];

/// `OPENAI_GPT_OSS_EFFORT`: flat `reasoning_effort`, only low/medium/high.
const OPENAI_GPT_OSS_EFFORT: [(&str, &str); 6] = [
    ("minimal", "low"),
    ("low", "low"),
    ("medium", "medium"),
    ("high", "high"),
    ("xhigh", "high"),
    ("max", "high"),
];

fn table<'m>(map: &'m [(&str, &str)], level: &str) -> &'m str {
    map.iter()
        .find(|(l, _)| *l == level)
        .map(|(_, e)| *e)
        .unwrap_or("high")
}

/// Bedrock thinking/reasoning body fields (the
/// `additionalModelRequestFields` standard branches), in upstream priority
/// order: Claude → adaptive/budget thinking; gpt-oss → flat
/// `reasoning_effort`; other gpt-* → nested `reasoning.effort`; anything
/// else → typed no-op.
pub fn bedrock_thinking_fields(
    meta: &ThinkingMeta,
    model_id: &str,
    level: Option<&str>,
) -> Option<Vec<(String, Value)>> {
    let l = level?;
    if !meta.reasoning {
        return None;
    }
    let cands = bedrock_model_candidates(model_id);
    if cands.iter().any(|c| c.contains("claude")) {
        if supports_adaptive_thinking(model_id) {
            return Some(vec![
                (
                    "thinking".into(),
                    json!({"type": "adaptive", "display": "summarized"}),
                ),
                (
                    "output_config".into(),
                    json!({"effort": map_thinking_level_to_effort(meta, l)}),
                ),
            ]);
        }
        // Budget-based Claude: xhigh/max clamp to the high budget
        // (bedrock-converse-stream.ts `defaultBudgets`).
        return Some(vec![
            (
                "thinking".into(),
                json!({"type": "enabled", "budget_tokens": thinking_budget(l), "display": "summarized"}),
            ),
            (
                "anthropic_beta".into(),
                json!("interleaved-thinking-2025-05-14"),
            ),
        ]);
    }
    if cands.iter().any(|c| c.contains("gpt-oss")) {
        return Some(vec![(
            "reasoning_effort".into(),
            json!(table(&OPENAI_GPT_OSS_EFFORT, l)),
        )]);
    }
    if cands.iter().any(|c| c.contains("gpt-")) {
        let effort = meta
            .level(l)
            .unwrap_or_else(|| table(&OPENAI_GPT_EFFORT, l).to_string());
        return Some(vec![("reasoning".into(), json!({"effort": effort}))]);
    }
    None
}

/// Builds the driver from CLI values + resolved credentials (WP-303 order:
/// stored `auth.json` credential, then ambient env var).
/// WP-701: true for every provider name `build_provider` can serve (built-in
/// drivers incl. `fake`). Anything else may be an extension-registered
/// provider: the core defers to the sidecar `ready` payload and routes it via
/// the bridge (typed error if never registered).
pub fn is_builtin_provider(name: &str) -> bool {
    matches!(
        name,
        "fake"
            | "anthropic"
            | "azure"
            | "azure-openai"
            | "amazon-bedrock"
            | "cloudflare-workers-ai"
            | "cloudflare-ai-gateway"
            | "google"
            | "google-vertex"
            | "kimi-coding"
            | "llama"
            | "minimax"
            | "minimax-cn"
            | "mistral"
            | "openai-codex"
    ) || compat_family_base(name).is_some()
        || is_gateway_provider(name)
        || not_supported_v0(name).is_some()
}

/// E5S13: the retry + cache-warming wire state for the provider builds —
/// `(retry policy, cache active)`.
pub type WirePolicy = (RetryPolicy, bool);

/// E5S13 bug round 1: resolve the wire state ONCE from the MERGED settings
/// (agent-dir `settings.json` + the trusted project `.pi/settings.json`
/// merge — WP-1103) and carry it into every driver build (startup +
/// runtime model swaps). Reading the agent-dir file directly at build time
/// (the old `wire_settings`) silently ignored the project-level values the
/// merge produces. Absent `retry`/`cacheWarming` = the upstream defaults
/// (retry on, caching on).
pub(crate) fn wire_policy(cfg: &crate::config::AgentConfig) -> WirePolicy {
    let retry = cfg
        .retry
        .as_ref()
        .map(RetryPolicy::from_settings)
        .unwrap_or_default();
    (retry, cfg.cache_warming.as_deref() != Some("off"))
}

pub fn build_provider(
    name: &str,
    model: Option<&str>,
    agent_dir: &std::path::Path,
    wire: &WirePolicy,
) -> Result<Option<ProviderDriver>> {
    build_provider_keyed(name, model, agent_dir, None, wire)
}

/// Runs a future on a dedicated worker thread with a current-thread runtime
/// (the sync `build_provider` entry points may run inside a tokio context —
/// the same pattern as the kimi-coding oauth refresh worker, src/oauth.rs).
pub(crate) fn block_on_worker<T>(fut: impl Future<Output = T> + Send + 'static) -> T
where
    T: Send + 'static,
{
    std::thread::Builder::new()
        .name("provider-build".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime for the provider build");
            rt.block_on(fut)
        })
        .expect("spawning the provider worker")
        .join()
        .expect("the provider worker panicked")
}

/// E5S12: `--api-key` — the non-persistent API-key override (upstream
/// `setRuntimeApiKey`): for THIS run only, it replaces the resolved key
/// (auth.json → env) at every api-key seam; it is never written to
/// auth.json. Providers without an api-key seam (amazon-bedrock's env
/// credentials, plugin drivers) ignore the override.
///
/// E5S7 fix-round-2 RESIDUAL (documented, not fixed): this catalog path
/// builds drivers from the BUNDLED catalog (`ThinkingMeta::for_model`, no
/// sampling data attached) — it never consults the EFFECTIVE registry, so
/// a `modelOverrides` entry targeting a bundled-catalog model (an
/// override-only provider, or a non-gateway shadowing provider whose id
/// `owner()` declines) merges into the registry but is still ignored on
/// the WIRE (the models.json `build_driver` path DOES honor the override
/// layer — E5S7 fix round 2). Closing this needs the effective registry
/// threaded through the catalog dispatch (E5S6/E5S13 driver machinery) —
/// structural, flagged for the orchestrator instead of forced.
pub fn build_provider_keyed(
    name: &str,
    model: Option<&str>,
    agent_dir: &std::path::Path,
    api_key_override: Option<&str>,
    wire: &WirePolicy,
) -> Result<Option<ProviderDriver>> {
    // E5S12: the key seam behind `--api-key` (see `build_provider_keyed`).
    let key_for = |provider: &str| -> Result<String> {
        match api_key_override {
            Some(k) => Ok(k.to_string()),
            None => crate::auth::resolve_api_key(provider, agent_dir),
        }
    };
    // E5S13: the wire state from the merged settings (resolved once at
    // startup — `wire_policy`); the compat surface resolves per model
    // (catalog + models.json).
    let (retry, cache_active) = wire.clone();
    let cache_long = std::env::var("PI_CACHE_RETENTION")
        .map(|v| v == "long")
        .unwrap_or(false);
    match name {
		"fake" => Ok(None),
		"anthropic" => {
			let model = model.context("--provider anthropic requires --model <id>")?;
			let key = key_for("anthropic")?;
			let base = std::env::var("ANTHROPIC_BASE_URL").unwrap_or_else(|_| "https://api.anthropic.com".into());
			Ok(Some(ProviderDriver::Anthropic(Arc::new(
				AnthropicDriver::new(base, key, model.to_string())
					.with_thinking(ThinkingMeta::for_model(name, model), None)
					.with_retry(retry.clone())
					.with_compat(compat::resolve(name, model, agent_dir))
					.with_cache(cache_active, cache_long),
			))))
		}
		"kimi-coding" => {
			// E3S4/WP-1404: the core-native oauth builtin — the stored oauth
			// credential is refreshed when < 5 min remain (upstream margin)
			// and the rotated credential is written back; the api_key
			// credential / KIMI_API_KEY env fallback is upstream
			// `envApiKeyAuth` behavior (resolve_api_key).
			let model = model.context("--provider kimi-coding requires --model <id>")?;
			let key = match crate::oauth::stored(agent_dir, crate::oauth::KIMI_CODING)? {
				Some(_) => crate::oauth::resolve_kimi_coding_bearer(agent_dir)?,
				None => {
					// Upstream envApiKeyAuth order: stored api_key credential,
					// then the ambient KIMI_API_KEY. Nothing at all: steer at
					// the core-native login (typed error, before the run).
					if !crate::auth::has_api_key_credential(agent_dir, "kimi-coding")
						&& std::env::var("KIMI_API_KEY").is_err()
					{
						anyhow::bail!(
							"no credential for kimi-coding — run `pi-rust auth login kimi-coding` (account sign-in) or set KIMI_API_KEY"
						)
					}
					key_for("kimi-coding")?
				}
			};
			// Upstream baseUrl (https://api.kimi.com/coding/v1); KIMI_BASE_URL
			// override for local/mock endpoints (e2e — no real provider traffic).
				let base = std::env::var("KIMI_BASE_URL")
					.unwrap_or_else(|_| "https://api.kimi.com/coding/v1".into());
				Ok(Some(ProviderDriver::OpenAi(Arc::new(
					OpenAiDriver::new(base, key, model.to_string())
						.with_thinking(ThinkingMeta::for_model(name, model), None)
						.with_retry(retry.clone())
						.with_compat(compat::resolve(name, model, agent_dir))
						.with_cache(cache_active, cache_long),
				))))
		}
		p if compat_family_base(p).is_some() => {
			let model = model.with_context(|| format!("--provider {p} requires --model <id>"))?;
			let key = key_for(p)?;
			let env_name = format!("{p}_BASE_URL").to_uppercase();
			let base = std::env::var(env_name.as_str())
				.unwrap_or_else(|_| compat_family_base(p).unwrap().to_string());
			Ok(Some(ProviderDriver::OpenAi(Arc::new(
				OpenAiDriver::new(base, key, model.to_string())
					.with_thinking(ThinkingMeta::for_model(p, model), None)
					.with_retry(retry.clone())
					.with_compat(compat::resolve(p, model, agent_dir))
					.with_cache(cache_active, cache_long),
			))))
		}
		"azure" | "azure-openai" => {
			let name = "azure";
			let model = model.context("--provider azure requires --model <id>")?;
			let key = key_for(name)?;
			// base: AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME ->
			// https://{resource}.openai.azure.com/openai/v1 (upstream
			// azure-openai-config.ts: azure hosts get /openai/v1 as base path).
			let base = match (
				std::env::var("AZURE_OPENAI_BASE_URL").ok().filter(|b| !b.trim().is_empty()),
				std::env::var("AZURE_OPENAI_RESOURCE_NAME").ok().filter(|b| !b.trim().is_empty()),
			) {
				(Some(b), _) => b.trim().trim_end_matches('/').to_string(),
				(None, Some(resource)) => format!("https://{resource}.openai.azure.com/openai/v1"),
				(None, None) => {
					anyhow::bail!("azure requires AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME")
				}
			};
			// deployment: AZURE_OPENAI_DEPLOYMENT_NAME_MAP (model=deployment, comma
			// separated) or the catalog model id.
			let deployment = std::env::var("AZURE_OPENAI_DEPLOYMENT_NAME_MAP")
				.ok()
				.and_then(|map| {
					map.split(',')
						.filter_map(|e| {
							let (id, dep) = e.trim().split_once('=')?;
							if id.trim() == model {
								Some(dep.trim().to_string())
							} else {
								None
							}
						})
						.next()
				})
				.unwrap_or_else(|| model.to_string());
			let api_version = std::env::var("AZURE_OPENAI_API_VERSION")
				.ok()
				.filter(|v| !v.trim().is_empty())
				.unwrap_or_else(|| "v1".into());
			Ok(Some(ProviderDriver::OpenAi(Arc::new(
				OpenAiDriver::new_azure(base, key, model.to_string(), deployment, api_version)
					.with_thinking(ThinkingMeta::for_model(name, model), None)
					.with_retry(retry.clone())
					.with_compat(compat::resolve(name, model, agent_dir))
					.with_cache(cache_active, cache_long),
			))))
		}
		"amazon-bedrock" => {
			let model = model.context("--provider amazon-bedrock requires --model <id>")?;
			// Env credentials only in v0 (profile files are a typed rejection).
			if std::env::var("AWS_PROFILE").is_ok() {
				anyhow::bail!("amazon-bedrock: AWS_PROFILE file credentials are not supported in v0 (env keys only)")
			}
			let access = std::env::var("AWS_ACCESS_KEY_ID")
				.context("amazon-bedrock requires AWS_ACCESS_KEY_ID (env credentials; AWS_PROFILE files are not supported in v0)")?;
			let secret = std::env::var("AWS_SECRET_ACCESS_KEY")
				.context("amazon-bedrock requires AWS_SECRET_ACCESS_KEY")?;
			let token = std::env::var("AWS_SESSION_TOKEN").ok().filter(|t| !t.is_empty());
			let region = std::env::var("AWS_REGION")
				.ok()
				.filter(|r| !r.is_empty())
				.unwrap_or_else(|| "us-east-1".into());
			Ok(Some(ProviderDriver::Bedrock(Arc::new(
				bedrock::BedrockDriver::new(region, access, secret, token, model.to_string())
					.with_thinking(ThinkingMeta::for_model(name, model), None)
					.with_retry(retry.clone()),
			))))
		}
		"cloudflare-workers-ai" | "cloudflare-ai-gateway" => {
			let model = model
				.with_context(|| format!("--provider {name} requires --model <id>"))?;
			let key = key_for(name)?;
			let account = std::env::var("CLOUDFLARE_ACCOUNT_ID")
				.with_context(|| format!("{name} requires CLOUDFLARE_ACCOUNT_ID"))?;
			// Upstream catalog baseUrl placeholders, materialized from env:
			// workers-ai -> .../ai/v1 (OpenAI-compatible), gateway chat ->
			// .../compat (unified API), both OpenAI-completions wire.
			let base = match name {
				"cloudflare-workers-ai" => {
					format!("https://api.cloudflare.com/client/v4/accounts/{account}/ai/v1")
				}
				_ => {
					let gateway = std::env::var("CLOUDFLARE_GATEWAY_ID")
						.context("cloudflare-ai-gateway requires CLOUDFLARE_GATEWAY_ID")?;
					format!("https://gateway.ai.cloudflare.com/v1/{account}/{gateway}/compat")
				}
			};
			Ok(Some(ProviderDriver::OpenAi(Arc::new(
				OpenAiDriver::new(base, key, model.to_string())
					.with_thinking(ThinkingMeta::for_model(name, model), None)
					.with_retry(retry.clone())
					.with_compat(compat::resolve(name, model, agent_dir))
					.with_cache(cache_active, cache_long),
			))))
		}
		"google" => {
			let model = model.context("--provider google requires --model <id>")?;
			let key = key_for("google")?;
			let base = std::env::var("GOOGLE_BASE_URL")
				.unwrap_or_else(|_| "https://generativelanguage.googleapis.com/v1beta".into());
			Ok(Some(ProviderDriver::Google(Arc::new(
				google::GoogleDriver::new(base, key, model.to_string())
					.with_thinking(ThinkingMeta::for_model(name, model), None)
					.with_retry(retry.clone()),
			))))
		}
		"google-vertex" => {
			let model = model.context("--provider google-vertex requires --model <id>")?;
			let key = key_for("google-vertex")?;
			// v0: explicit API key only (x-goog-api-key). ADC/bearer needs the
			// gcloud token flow, which is a typed rejection here.
			let project = std::env::var("GOOGLE_CLOUD_PROJECT")
				.context("--provider google-vertex requires GOOGLE_CLOUD_PROJECT (API key auth; ADC is not supported in v0)")?;
			let location = std::env::var("GOOGLE_CLOUD_LOCATION")
				.context("--provider google-vertex requires GOOGLE_CLOUD_LOCATION (API key auth; ADC is not supported in v0)")?;
			let base = std::env::var("GOOGLE_VERTEX_BASE_URL")
				.unwrap_or_else(|_| format!("https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}/publishers/google"));
			Ok(Some(ProviderDriver::Google(Arc::new(
				google::GoogleDriver::new(base, key, model.to_string())
					.with_thinking(ThinkingMeta::for_model(name, model), None)
					.with_retry(retry.clone()),
			))))
		}
		"minimax" | "minimax-cn" => {
			// E5S6 slice b: the Anthropic-compatible endpoints — the committed
			// catalog base URL (D14; one base per provider, every model shares
			// it, pinned by the e5s6b table test), the driver appends
			// /v1/messages.
			let model = model.with_context(|| format!("--provider {name} requires --model <id>"))?;
			let key = key_for(name)?;
			let env_name = format!("{name}_BASE_URL").to_uppercase();
			let base = std::env::var(env_name.as_str()).unwrap_or_else(|_| match name {
				"minimax" => "https://api.minimax.io/anthropic",
				_ => "https://api.minimaxi.com/anthropic",
				}.to_string());
			Ok(Some(ProviderDriver::Anthropic(Arc::new(
				AnthropicDriver::new(base, key, model.to_string())
					.with_thinking(ThinkingMeta::for_model(name, model), None)
					.with_retry(retry.clone())
					.with_compat(compat::resolve(name, model, agent_dir))
					.with_cache(cache_active, cache_long),
			))))
		}
		p if is_gateway_provider(p) => build_gateway_provider(p, model, agent_dir, api_key_override, wire),
		"openai-codex" => {
			// E5S6 slice c: the codex-backend (openai-codex-responses shape
			// against chatgpt.com/backend-api). Auth seam: the stored
			// ChatGPT oauth credential first (refreshed core-side; the
			// account id comes from the token's chatgpt_account_id claim,
			// as upstream does), then the api-key seam (OPENAI_API_KEY /
			// auth.json api_key credential) carrying a pasted ChatGPT
			// sign-in token — a non-ChatGPT credential is a typed
			// rejection naming the missing piece.
			let model = model.context("--provider openai-codex requires --model <id>")?;
			let (token, account_id) = match crate::oauth::resolve_openai_codex(agent_dir)? {
				Some(pair) => pair,
				None => {
					let key = key_for("openai-codex")?;
					let account_id = crate::oauth::jwt_chatgpt_account(&key).ok_or_else(|| {
						anyhow::anyhow!(
							"the openai-codex credential must be a ChatGPT sign-in token (a JWT carrying the chatgpt_account_id claim), not an OpenAI API key — run `pi-rust auth login openai-codex` (ChatGPT subscription sign-in) or set OPENAI_API_KEY to the ChatGPT sign-in token"
						)
					})?;
					(key, account_id)
				}
			};
			let base = std::env::var("OPENAI_CODEX_BASE_URL")
				.unwrap_or_else(|_| "https://chatgpt.com/backend-api".into());
			Ok(Some(ProviderDriver::Responses(Arc::new(
				responses::ResponsesDriver::new(base, token, model.to_string())
					.with_codex(account_id)
					.with_thinking(ThinkingMeta::for_model(name, model), None)
					.with_retry(retry.clone())
					.with_compat(compat::resolve(name, model, agent_dir))
					.with_cache(cache_active, cache_long),
			))))
		}
		"mistral" => {
			// E5S6 slice c: the Mistral `conversations` wire — the committed
			// catalog base URL (D14; the driver appends /v1/chat/completions).
			let model = model.context("--provider mistral requires --model <id>")?;
			let key = key_for("mistral")?;
			let base = std::env::var("MISTRAL_BASE_URL")
				.unwrap_or_else(|_| "https://api.mistral.ai".into());
			Ok(Some(ProviderDriver::Mistral(Arc::new(
				mistral::MistralDriver::new(base, key, model.to_string())
					.with_thinking(ThinkingMeta::for_model(name, model), None)
					.with_retry(retry.clone())
					.with_compat(compat::resolve(name, model, agent_dir)),
			))))
		}
		p if not_supported_v0(p).is_some() => {
			anyhow::bail!("provider {p} is not supported in v0 (upstream wire API: {})", not_supported_v0(p).unwrap())
		}
		// E5S16 (ADR 0007): the core-native llama.cpp provider — the model
		// resolves against the local router's catalog (LLAMA_BASE_URL); the
		// wire is OpenAI chat/completions, so the driver is the built-in
		// OpenAiDriver at `{server}/v1` (upstream provider.ts). The sync
		// entry point runs the async catalog resolution on a worker thread
		// (the oauth.rs block_on pattern — the caller may be in a tokio
		// context).
		"llama" => {
			let model = model.context(
				"--provider llama requires --model <id> (a llama.cpp server catalog model, or a Hugging Face GGUF repo org/repo[:QUANT] to download)",
			)?;
			crate::provider::llama::build_llama_provider(model, agent_dir, api_key_override)
				.map(Some)
		}
		other => anyhow::bail!("unknown provider {other} (supported: fake, anthropic, google, google-vertex, azure, cloudflare-workers-ai, cloudflare-ai-gateway, amazon-bedrock, kimi-coding, llama, openai, groq, cerebras, deepseek, together, huggingface, openrouter, ant-ling, baseten, moonshotai, moonshotai-cn, nvidia, qwen-token-plan, qwen-token-plan-cn, qwen-token-plan-individual, qwen-token-plan-individual-cn, xiaomi, xiaomi-token-plan-ams, xiaomi-token-plan-cn, xiaomi-token-plan-sgp, zai, zai-coding-cn, minimax, minimax-cn, fireworks, opencode, opencode-go, vercel-ai-gateway, mistral, typesafe, openai-codex)"),
	}
}

impl ModelDriver for Arc<OpenAiDriver> {
    fn complete<'a>(
        &'a self,
        convo: &'a [Value],
        on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Result<AssistantTurn>> + Send + 'a>> {
        self.as_ref().complete(convo, on_delta)
    }
}

impl ModelDriver for Arc<AnthropicDriver> {
    fn complete<'a>(
        &'a self,
        convo: &'a [Value],
        on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Result<AssistantTurn>> + Send + 'a>> {
        self.as_ref().complete(convo, on_delta)
    }
}

// ---------------------------------------------------------------------------
// E5S13: provider error classes + policy-driven automatic retry.
//
// The WP-904 single automatic retry became the upstream `retry.*` policy
// (settings.md / ai/src/utils/retry.ts): bounded attempts with exponential
// backoff (`baseDelayMs * 2^(attempt-1)`, capped by `maxAgentDelayMs`),
// retryable classes per the upstream classification (408/409/429/5xx and
// transport failures; quota/billing exhaustion is NOT retryable), and the
// server-requested `Retry-After` delay capped by `retry.provider.maxRetryDelayMs`.

/// The upstream retry policy (ai/src/utils/retry.ts `RetryPolicy`) plus the
/// `retry.provider.maxRetryDelayMs` cap. Defaults are the upstream settings
/// defaults (settings.md: enabled, maxRetries 3, baseDelayMs 2000,
/// maxAgentDelayMs 60000; provider.maxRetryDelayMs 60000).
#[derive(Clone, Debug)]
pub struct RetryPolicy {
    /// `retry.enabled` — false: one attempt, no retries.
    pub enabled: bool,
    /// `retry.maxRetries` — retry attempts (the initial call never counts).
    pub max_retries: u32,
    /// `retry.baseDelayMs` — initial exponential-backoff delay.
    pub base_delay_ms: u64,
    /// `retry.maxAgentDelayMs` — cap for each computed delay.
    pub max_agent_delay_ms: u64,
    /// `retry.provider.maxRetryDelayMs` — cap for the server-requested
    /// (Retry-After) delay; 0 disables the cap.
    pub max_retry_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2000,
            max_agent_delay_ms: 60_000,
            max_retry_delay_ms: 60_000,
        }
    }
}

impl RetryPolicy {
    /// The effective policy from the settings `retry` object (E5S13): absent
    /// fields keep the upstream defaults.
    pub fn from_settings(s: &crate::config::RetrySettings) -> Self {
        let d = RetryPolicy::default();
        Self {
            enabled: s.enabled.unwrap_or(d.enabled),
            max_retries: s.max_retries.unwrap_or(d.max_retries),
            base_delay_ms: s.base_delay_ms.unwrap_or(d.base_delay_ms),
            max_agent_delay_ms: s.max_agent_delay_ms.unwrap_or(d.max_agent_delay_ms),
            max_retry_delay_ms: s
                .provider
                .as_ref()
                .and_then(|p| p.max_retry_delay_ms)
                .unwrap_or(d.max_retry_delay_ms),
        }
    }

    /// Upstream `retryDelayMs`: `baseDelayMs * 2^(attempt-1)`, capped by
    /// `maxAgentDelayMs` (1-indexed attempts).
    pub fn delay_ms(&self, attempt: u32) -> u64 {
        let exp = 2u128.saturating_pow(attempt.saturating_sub(1));
        let delay = (self.base_delay_ms as u128).saturating_mul(exp);
        let delay = delay.min(u64::MAX as u128);
        (delay as u64).min(self.max_agent_delay_ms)
    }
}

/// Upstream's non-retryable provider-limit errors (ai/src/utils/retry.ts
/// `NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN`): quota/billing/subscription
/// exhaustion returned as 429/5xx — deterministic, never retried. Stdlib
/// substring check (case-insensitive), no regex.
fn is_non_retryable_limit_error(body: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "gousagelimiterror",
        "freeusagelimiterror",
        "monthly usage limit reached",
        "available balance",
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
        "subscription_sharing_usage_limit_exceeded",
        "subscription_sharing_workplace_individual_usage_limit_exceeded",
    ];
    let lower = body.to_ascii_lowercase();
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// Classified provider failure. The user message never contains the API key
/// or a URL (redaction requirement).
#[derive(Clone, Debug)]
pub enum ProviderFailure {
    /// Non-retryable HTTP error (401/403 and the other 4xx).
    Http { status: u16, body: String },
    /// HTTP 429 — retryable, honoring Retry-After (capped).
    RateLimited { retry_after_secs: u64, body: String },
    /// HTTP 5xx (and 408/409 — upstream `isRetryableProviderError`) —
    /// retryable.
    Server { status: u16, body: String },
    /// Transport-level failure (connect/timeout/reset) — retryable.
    Network { detail: String },
}

impl ProviderFailure {
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::Server { .. } | Self::Network { .. }
        )
    }

    /// The retryable HTTP statuses (upstream `isRetryableProviderError`:
    /// 408, 409, 429, >= 500 — plus the `x-should-retry` header, which the
    /// core drivers do not set).
    fn is_retryable_status(status: u16) -> bool {
        status == 408 || status == 409 || status == 429 || (500..600).contains(&status)
    }

    /// True when the failure body says a deterministic provider limit
    /// (quota/billing exhaustion) — not retryable even on 429/5xx.
    fn is_limit_error(&self) -> bool {
        match self {
            Self::Http { body, .. }
            | Self::RateLimited { body, .. }
            | Self::Server { body, .. } => is_non_retryable_limit_error(body),
            Self::Network { .. } => false,
        }
    }

    /// Actionable, redacted user-facing message.
    pub fn message(&self, name: &str) -> String {
        let clip = |b: &str| b.chars().take(160).collect::<String>();
        match self {
            Self::Http { status, body } => {
                if *status == 401 || *status == 403 {
                    let mut m = format!(
                        "provider {name} rejected the API key (HTTP {status}) — check the stored credential or the environment variable"
                    );
                    if !body.is_empty() {
                        m.push_str(&format!(" (provider: {})", clip(body)));
                    }
                    m
                } else {
                    let mut m = format!("provider {name} error (HTTP {status})");
                    if !body.is_empty() {
                        m.push_str(&format!(": {}", clip(body)));
                    }
                    m
                }
            }
            Self::RateLimited {
                retry_after_secs,
                body,
            } => {
                let mut m = format!(
                    "provider {name} rate limit (HTTP 429) — automatic retries exhausted; try again in ~{retry_after_secs}s"
                );
                if !body.is_empty() {
                    m.push_str(&format!(" (provider: {})", clip(body)));
                }
                m
            }
            Self::Server { status, body } => {
                let mut m =
                    format!("provider {name} returned HTTP {status} — automatic retries exhausted");
                if !body.is_empty() {
                    m.push_str(&format!(" (provider: {})", clip(body)));
                }
                m
            }
            Self::Network { detail } => format!(
                "network error talking to provider {name} ({detail}) — automatic retries exhausted"
            ),
        }
    }
}

/// E5S7: true when the models.json header chain carries an explicit
/// `authorization` entry (case-insensitive) — the driver's default auth
/// header then yields to it instead of duplicating it (upstream
/// `withConfiguredAuth`: the configured Authorization wins).
pub(crate) fn has_explicit_authorization(
    headers: &std::collections::BTreeMap<String, String>,
) -> bool {
    headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("authorization"))
}

/// E5S7: apply the models.json header chain (resolved values) to a request
/// builder — every entry rides the request (header names/values that are
/// not valid HTTP header syntax fail at request build, typed).
pub(crate) fn apply_extra_headers(
    mut req: reqwest::RequestBuilder,
    headers: &std::collections::BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        req = req.header(name.as_str(), value.as_str());
    }
    req
}

/// Send a provider request with the policy-driven automatic retry (E5S13 —
/// the WP-904 single retry generalized to the upstream `retry.*` settings).
/// `build` recreates the request per attempt (`send` consumes the builder).
pub async fn send_with_retry_with(
    build: impl Fn() -> reqwest::RequestBuilder,
    policy: &RetryPolicy,
) -> Result<reqwest::Response, ProviderFailure> {
    let max_attempts = if policy.enabled {
        policy.max_retries
    } else {
        0
    };
    let mut attempt = 0u32;
    loop {
        let failure = match build().send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(5);
                let body = resp.text().await.unwrap_or_default();
                match status.as_u16() {
                    429 => ProviderFailure::RateLimited {
                        retry_after_secs: retry_after,
                        body,
                    },
                    s if ProviderFailure::is_retryable_status(s) => {
                        ProviderFailure::Server { status: s, body }
                    }
                    s => ProviderFailure::Http { status: s, body },
                }
            }
            Err(e) => {
                let detail = if e.is_timeout() {
                    "timeout"
                } else if e.is_connect() {
                    "connection failed"
                } else {
                    "request failed"
                };
                ProviderFailure::Network {
                    detail: detail.into(),
                }
            }
        };
        // Retryable class AND not a deterministic provider limit AND budget
        // left (upstream `retryAssistantCall`: non-retryable errors fail
        // fast, the budget bounds the attempts).
        if !failure.retryable() || failure.is_limit_error() || attempt >= max_attempts {
            return Err(failure);
        }
        attempt += 1;
        let delay = match &failure {
            ProviderFailure::RateLimited {
                retry_after_secs, ..
            } => {
                // The server-requested delay, capped by
                // `retry.provider.maxRetryDelayMs` (0 = no cap).
                let ms = retry_after_secs.saturating_mul(1000);
                let ms = if policy.max_retry_delay_ms == 0 {
                    ms
                } else {
                    ms.min(policy.max_retry_delay_ms)
                };
                std::time::Duration::from_millis(ms)
            }
            _ => std::time::Duration::from_millis(policy.delay_ms(attempt)),
        };
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// E5S13 bug round 1: the default wire state for the build tests (the
    /// temp agent dirs carry no settings.json).
    fn wire() -> super::WirePolicy {
        (super::RetryPolicy::default(), true)
    }

    /// HTTP mock: serves queued (status, retry-after, body) per request and
    /// counts the requests. One request per connection (the test clients do
    /// not pool).
    fn status_mock(
        responses: Vec<(u16, Option<u64>, &str)>,
        max: usize,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        let responses: Vec<(u16, Option<u64>, String)> = responses
            .into_iter()
            .map(|(st, ra, b)| (st, ra, b.to_string()))
            .collect();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for n in 0..max {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let mut have = 0usize;
                while !buf[..have].windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf[have..]) {
                        Ok(k) if k > 0 => have += k,
                        _ => break,
                    }
                    if have == buf.len() {
                        buf.resize(have * 2, 0);
                    }
                }
                if have == 0 {
                    break;
                }
                let (status, retry_after, body) = responses[n % responses.len()].clone();
                hits2.fetch_add(1, Ordering::SeqCst);
                let mut resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n",
                    body.len()
                );
                if let Some(secs) = retry_after {
                    resp += &format!("retry-after: {secs}\r\n");
                }
                resp += "\r\n";
                resp += &body;
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        (base, hits)
    }

    const ECHO_SSE: &str = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"echo\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    fn test_convo() -> Vec<Value> {
        vec![json!({"role":"user","content":[{"type":"text","text":"hi"}]})]
    }

    /// WP-904: 401 → key guidance, no retry, redacted.
    #[tokio::test]
    async fn wp904_401_fails_fast_with_key_guidance() {
        let (base, hits) = status_mock(vec![(401, None, "Invalid API key provided")], 4);
        let d = OpenAiDriver::new(base, "SECRET-KEY-123".into(), "gpt-4o-mini".into());
        let err = d
            .complete(&test_convo(), Box::new(|_| {}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("rejected the API key"), "{err}");
        assert!(!err.contains("SECRET-KEY-123"), "redaction: {err}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "401 must not be retried");
    }

    /// A fast policy for the retry tests (the backoff is measured, not
    /// slept through at production cadence).
    fn fast_policy(max_retries: u32) -> RetryPolicy {
        RetryPolicy {
            enabled: true,
            max_retries,
            base_delay_ms: 10,
            max_agent_delay_ms: 10_000,
            max_retry_delay_ms: 60_000,
        }
    }

    /// E5S13 (WP-904 generalized): the mock fails N times then succeeds →
    /// the run succeeds after N retries (the configured budget).
    #[tokio::test]
    async fn e5s13_retry_succeeds_after_configured_retries() {
        let (base, hits) = status_mock(
            vec![
                (500, None, "boom"),
                (500, None, "boom"),
                (200, None, ECHO_SSE),
            ],
            6,
        );
        let d =
            OpenAiDriver::new(base, "k".into(), "gpt-4o-mini".into()).with_retry(fast_policy(3));
        let turn = d
            .complete(&test_convo(), Box::new(|_| {}))
            .await
            .expect("the run succeeds within the retry budget");
        assert_eq!(turn.text.as_deref(), Some("echo"));
        assert_eq!(hits.load(Ordering::SeqCst), 3, "two failures + one success");
    }

    /// E5S13: exceeding maxRetries → the typed error after exactly the
    /// configured count (initial call + maxRetries attempts).
    #[tokio::test]
    async fn e5s13_retry_exhausted_typed_error_after_exact_count() {
        let (base, hits) = status_mock(vec![(500, None, "boom")], 6);
        let d =
            OpenAiDriver::new(base, "k".into(), "gpt-4o-mini".into()).with_retry(fast_policy(2));
        let err = d
            .complete(&test_convo(), Box::new(|_| {}))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("HTTP 500") && err.contains("automatic retries exhausted"),
            "{err}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "initial + exactly 2 retries"
        );
    }

    /// E5S13: 429 exhaustion keeps the rate-limit guidance.
    #[tokio::test]
    async fn e5s13_429_exhaustion_keeps_rate_limit_guidance() {
        let (base, hits) = status_mock(vec![(429, None, "slow down")], 6);
        let d =
            OpenAiDriver::new(base, "k".into(), "gpt-4o-mini".into()).with_retry(fast_policy(1));
        let err = d
            .complete(&test_convo(), Box::new(|_| {}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("rate limit") && err.contains("429"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "initial + exactly 1 retry");
    }

    /// E5S13: exponential backoff — `baseDelayMs * 2^(attempt-1)`, summed.
    #[tokio::test]
    async fn e5s13_retry_backoff_is_exponential() {
        let (base, hits) = status_mock(vec![(500, None, "boom")], 6);
        let d = OpenAiDriver::new(base, "k".into(), "gpt-4o-mini".into()).with_retry(RetryPolicy {
            enabled: true,
            max_retries: 2,
            base_delay_ms: 60,
            max_agent_delay_ms: 10_000,
            max_retry_delay_ms: 60_000,
        });
        let t = std::time::Instant::now();
        let _ = d.complete(&test_convo(), Box::new(|_| {})).await;
        // 60ms + 120ms = 180ms of backoff (with slack for the timers).
        assert!(
            t.elapsed() >= std::time::Duration::from_millis(160),
            "backoff not honored: {:?}",
            t.elapsed()
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    /// E5S13: 429 honors Retry-After (capped), the retry succeeds.
    #[tokio::test]
    async fn e5s13_429_honors_retry_after_then_succeeds() {
        let (base, hits) = status_mock(vec![(429, Some(1), "slow down"), (200, None, ECHO_SSE)], 6);
        let d =
            OpenAiDriver::new(base, "k".into(), "gpt-4o-mini".into()).with_retry(fast_policy(3));
        let t = std::time::Instant::now();
        let turn = d
            .complete(&test_convo(), Box::new(|_| {}))
            .await
            .expect("the retried request succeeds");
        assert!(
            t.elapsed() >= std::time::Duration::from_millis(900),
            "retry-after not honored: {:?}",
            t.elapsed()
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(turn.text.as_deref(), Some("echo"));
    }

    /// E5S13: quota/billing exhaustion (upstream NON_RETRYABLE class) is not
    /// retried even on a 429/5xx status.
    #[tokio::test]
    async fn e5s13_quota_exhaustion_is_not_retried() {
        let (base, hits) = status_mock(
            vec![(429, None, r#"{"error":{"code":"insufficient_quota"}}"#)],
            6,
        );
        let d =
            OpenAiDriver::new(base, "k".into(), "gpt-4o-mini".into()).with_retry(fast_policy(3));
        let err = d
            .complete(&test_convo(), Box::new(|_| {}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("429"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "quota errors fail fast");
    }

    /// E5S13: `retry.enabled: false` → one attempt, no retries.
    #[tokio::test]
    async fn e5s13_retry_disabled_single_attempt() {
        let (base, hits) = status_mock(vec![(500, None, "boom")], 6);
        let d = OpenAiDriver::new(base, "k".into(), "gpt-4o-mini".into()).with_retry(RetryPolicy {
            enabled: false,
            ..RetryPolicy::default()
        });
        let _ = d
            .complete(&test_convo(), Box::new(|_| {}))
            .await
            .unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn e5s13_retry_policy_defaults_and_delay_curve() {
        // Upstream settings defaults (settings.md).
        let d = RetryPolicy::default();
        assert!(
            d.enabled
                && d.max_retries == 3
                && d.base_delay_ms == 2000
                && d.max_agent_delay_ms == 60_000
        );
        // retryDelayMs: base * 2^(attempt-1), capped.
        assert_eq!(d.delay_ms(1), 2000);
        assert_eq!(d.delay_ms(2), 4000);
        assert_eq!(d.delay_ms(3), 8000);
        let capped = RetryPolicy {
            max_agent_delay_ms: 5000,
            ..d.clone()
        };
        assert_eq!(capped.delay_ms(3), 5000);
        // from_settings: absent fields keep the defaults.
        let s = crate::config::RetrySettings {
            max_retries: Some(5),
            ..Default::default()
        };
        let p = RetryPolicy::from_settings(&s);
        assert_eq!(p.max_retries, 5);
        assert!(p.enabled && p.base_delay_ms == 2000);
    }

    /// WP-904: redaction — no key and no creds-bearing URL in error text.
    #[tokio::test]
    async fn wp904_redaction_never_leaks_key_or_url_creds() {
        let (base, _hits) = status_mock(vec![(401, None, "nope")], 4);
        let port = base.rsplit_once(':').unwrap().1;
        let creds_base = format!("http://user:pass@127.0.0.1:{port}");
        let d = OpenAiDriver::new(creds_base, "SECRET-KEY-123".into(), "gpt-4o-mini".into());
        let err = d
            .complete(&test_convo(), Box::new(|_| {}))
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains("SECRET-KEY-123"), "key leaked: {err}");
        assert!(!err.contains("user:pass@"), "url creds leaked: {err}");
        assert!(err.contains("rejected the API key"), "{err}");
    }

    #[test]
    fn build_cloudflare_requires_account_and_gateway() {
        let agent_dir = std::env::temp_dir().join(format!("pi-rust-cf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("auth.json"),
            serde_json::json!({"cloudflare-workers-ai":{"type":"api_key","key":"cf-key"},
			                   "cloudflare-ai-gateway":{"type":"api_key","key":"cf-key"}})
            .to_string(),
        )
        .unwrap();
        // workers-ai: account required.
        std::env::remove_var("CLOUDFLARE_ACCOUNT_ID");
        let err = build_provider(
            "cloudflare-workers-ai",
            Some("@cf/llama"),
            &agent_dir,
            &wire(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("CLOUDFLARE_ACCOUNT_ID"), "{err}");
        // gateway: account AND gateway id required.
        std::env::set_var("CLOUDFLARE_ACCOUNT_ID", "acct1");
        std::env::remove_var("CLOUDFLARE_GATEWAY_ID");
        let err = build_provider(
            "cloudflare-ai-gateway",
            Some("openai/gpt-4o"),
            &agent_dir,
            &wire(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("CLOUDFLARE_GATEWAY_ID"), "{err}");
        std::env::set_var("CLOUDFLARE_GATEWAY_ID", "gw1");
        // both build (driver internals verified by mock tests).
        match build_provider(
            "cloudflare-workers-ai",
            Some("@cf/llama"),
            &agent_dir,
            &wire(),
        )
        .unwrap()
        .unwrap()
        {
            ProviderDriver::OpenAi(_) => {}
            _ => panic!("expected OpenAi (workers-ai)"),
        }
        match build_provider(
            "cloudflare-ai-gateway",
            Some("openai/gpt-4o"),
            &agent_dir,
            &wire(),
        )
        .unwrap()
        .unwrap()
        {
            ProviderDriver::OpenAi(_) => {}
            _ => panic!("expected OpenAi (gateway)"),
        }
        std::env::remove_var("CLOUDFLARE_ACCOUNT_ID");
        std::env::remove_var("CLOUDFLARE_GATEWAY_ID");
    }

    #[test]
    fn build_google_and_vertex() {
        let agent_dir =
            std::env::temp_dir().join(format!("pi-rust-gbuild-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("auth.json"),
            serde_json::json!({"google":{"type":"api_key","key":"g-key"},
			                   "google-vertex":{"type":"api_key","key":"v-key"}})
            .to_string(),
        )
        .unwrap();
        // google: env base override + auth.json key.
        std::env::set_var("GOOGLE_BASE_URL", "http://127.0.0.1:1");
        match build_provider("google", Some("gemini-2.0-flash"), &agent_dir, &wire())
            .unwrap()
            .unwrap()
        {
            ProviderDriver::Google(_) => {}
            _ => panic!("expected Google"),
        }
        // vertex: project/location env required (typed error without them).
        std::env::remove_var("GOOGLE_CLOUD_PROJECT");
        std::env::remove_var("GOOGLE_CLOUD_LOCATION");
        let err = build_provider(
            "google-vertex",
            Some("gemini-2.0-flash-001"),
            &agent_dir,
            &wire(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("GOOGLE_CLOUD_PROJECT"), "{err}");
        std::env::set_var("GOOGLE_CLOUD_PROJECT", "proj-x");
        std::env::set_var("GOOGLE_CLOUD_LOCATION", "us-central1");
        std::env::remove_var("GOOGLE_VERTEX_BASE_URL");
        match build_provider(
            "google-vertex",
            Some("gemini-2.0-flash-001"),
            &agent_dir,
            &wire(),
        )
        .unwrap()
        .unwrap()
        {
            ProviderDriver::Google(_) => {}
            _ => panic!("expected Google (vertex)"),
        }
        std::env::remove_var("GOOGLE_BASE_URL");
        std::env::remove_var("GOOGLE_CLOUD_PROJECT");
        std::env::remove_var("GOOGLE_CLOUD_LOCATION");
    }

    #[test]
    fn build_provider_requires_credentials() {
        let agent_dir = std::env::temp_dir().join(format!(
            "pi-rust-bp-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::env::remove_var("OPENAI_API_KEY");
        std::env::remove_var("ANTHROPIC_API_KEY");
        let err = build_provider("openai", Some("m"), &agent_dir, &wire())
            .unwrap_err()
            .to_string();
        assert!(err.contains("OPENAI_API_KEY"), "{err}");
        let err = build_provider("anthropic", Some("m"), &agent_dir, &wire())
            .unwrap_err()
            .to_string();
        assert!(err.contains("ANTHROPIC_API_KEY"), "{err}");
        let err = build_provider("openai", None, &agent_dir, &wire())
            .unwrap_err()
            .to_string();
        assert!(err.contains("--model"), "{err}");
        assert!(build_provider("bogus", Some("m"), &agent_dir, &wire()).is_err());
        std::env::set_var("OPENAI_API_KEY", "test-key");
        match build_provider("openai", Some("m"), &agent_dir, &wire())
            .unwrap()
            .unwrap()
        {
            ProviderDriver::OpenAi(_) => {}
            _ => panic!("expected OpenAi"),
        }
        std::env::set_var("ANTHROPIC_API_KEY", "test-key");
        match build_provider("anthropic", Some("m"), &agent_dir, &wire())
            .unwrap()
            .unwrap()
        {
            ProviderDriver::Anthropic(_) => {}
            _ => panic!("expected Anthropic"),
        }
        std::env::remove_var("OPENAI_API_KEY");
        std::env::remove_var("ANTHROPIC_API_KEY");
    }
}

#[cfg(test)]
pub(crate) mod mock {
    /// Minimal mock: accepts ONE HTTP request, records it as
    /// `METHOD PATH\n<authorization line>\n<body>`, and answers with the raw HTTP payload.
    pub async fn start_mock(response: String, tx: tokio::sync::mpsc::Sender<String>) -> String {
        start_mock_bytes(response.into_bytes(), tx).await
    }

    /// Byte-exact variant for non-UTF8 responses (e.g. AWS event streams).
    pub async fn start_mock_bytes(
        response: Vec<u8>,
        tx: tokio::sync::mpsc::Sender<String>,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut recorded = false;
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(x) => x,
                    Err(_) => return,
                };
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            let s = String::from_utf8_lossy(&buf);
                            if let Some(h) = s.find("\r\n\r\n") {
                                let head = &s[..h];
                                let len = head
                                    .lines()
                                    .find_map(|l| {
                                        let lower = l.to_lowercase();
                                        lower
                                            .strip_prefix("content-length:")
                                            .and_then(|v| v.trim().parse::<usize>().ok())
                                    })
                                    .unwrap_or(0);
                                if buf.len() >= h + 4 + len {
                                    break;
                                }
                            }
                        }
                    }
                }
                let s = String::from_utf8_lossy(&buf).to_string();
                let head = s.split("\r\n\r\n").next().unwrap_or("").to_string();
                let body = s
                    .split_once("\r\n\r\n")
                    .map(|x| x.1.to_string())
                    .unwrap_or_default();
                let first = head.lines().next().unwrap_or_default();
                let mut parts = first.split_whitespace();
                let (method, path) = (
                    parts.next().unwrap_or("").to_string(),
                    parts.next().unwrap_or("").to_string(),
                );
                let headers: Vec<String> = head
                    .lines()
                    .skip(1)
                    .map(|l| l.trim().to_lowercase())
                    .collect();
                // Record only the first request: test channels are sized 1 and
                // a full channel would stall the mock on a retried request.
                if !recorded {
                    let _ = tx
                        .send(format!(
                            "{method} {path}\n{}\n---\n{body}",
                            headers.join("\n")
                        ))
                        .await;
                    recorded = true;
                }
                let _ = sock.write_all(&response).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    /// Wraps the SSE payload as a chunked 200 response (one chunk per line).
    pub fn sse_response(sse: &str) -> String {
        let mut out = String::from("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n");
        for line in sse.split_inclusive('\n') {
            if line.trim().is_empty() {
                continue;
            }
            let b = line.as_bytes();
            out.push_str(&format!("{:x}\r\n", b.len()));
            out.push_str(line);
            out.push_str("\r\n");
        }
        out.push_str("0\r\n\r\n");
        out
    }

    /// A pi-format conversation exercising all message roles.
    pub fn test_convo() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"role":"system","content":"SYS PROMPT","toolsAdded":[{"name":"bash","description":"d","parameters":{"type":"object"}}]}),
            serde_json::json!({"role":"user","content":[{"type":"text","text":"do it"}]}),
            serde_json::json!({"role":"assistant","content":[{"type":"text","text":"calling"},{"type":"toolCall","id":"tc_9","name":"bash","arguments":{"command":"ls"}}]}),
            serde_json::json!({"role":"toolResult","toolCallId":"tc_9","toolName":"bash","content":[{"type":"text","text":"file.txt"}],"isError":false}),
        ]
    }
}

/// OpenAI-compatible (chat/completions) family table: provider id →
/// default base URL. The original seven are verified against upstream
/// `packages/ai/src/providers/*.ts` (64a15f4, all `openAICompletionsApi()`);
/// the E5S6 slice-a fifteen come from the frozen catalog snapshot (D14 —
/// `catalog/data/*.json`, every entry `api: openai-completions`).
pub fn compat_family_base(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "openai" => "https://api.openai.com/v1",
        "groq" => "https://api.groq.com/openai/v1",
        "cerebras" => "https://api.cerebras.ai/v1",
        "deepseek" => "https://api.deepseek.com",
        "together" => "https://api.together.ai/v1",
        "huggingface" => "https://router.huggingface.co/v1",
        "openrouter" => "https://openrouter.ai/api/v1",
        // E5S6 slice a (2026-12-06): the openai-completions catalog family.
        "ant-ling" => "https://api.ant-ling.com/v1",
        "baseten" => "https://inference.baseten.co/v1",
        "moonshotai" => "https://api.moonshot.ai/v1",
        "moonshotai-cn" => "https://api.moonshot.cn/v1",
        "nvidia" => "https://integrate.api.nvidia.com/v1",
        "qwen-token-plan" => "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1",
        "qwen-token-plan-cn" => "https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1",
        "qwen-token-plan-individual" => {
            "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1"
        }
        "qwen-token-plan-individual-cn" => {
            "https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1"
        }
        "xiaomi" => "https://api.xiaomimimo.com/v1",
        "xiaomi-token-plan-ams" => "https://token-plan-ams.xiaomimimo.com/v1",
        "xiaomi-token-plan-cn" => "https://token-plan-cn.xiaomimimo.com/v1",
        "xiaomi-token-plan-sgp" => "https://token-plan-sgp.xiaomimimo.com/v1",
        "zai" => "https://api.z.ai/api/coding/paas/v4",
        "zai-coding-cn" => "https://open.bigmodel.cn/api/coding/paas/v4",
        _ => return None,
    })
}

/// Providers whose upstream wire API is NOT chat/completions: typed v0
/// rejection (name + wire API), not a silent wrong-family call.
/// E5S6 slice c removed `mistral` (conversations driver) and `openai-codex`
/// (codex-backend driver); `xai`/`meta`/`github-copilot` are the
/// sidecar-routed provider plugins (E4S2) — the core build path still
/// rejects them by name.
pub fn not_supported_v0(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "xai" => "responses",
        "meta" => "custom",
        "github-copilot" => "copilot",
        _ => return None,
    })
}

/// E5S6 slice b: the multi-API gateway providers — the wire API is a
/// property of the MODEL, not the provider (one provider serves
/// openai-completions, anthropic-messages and google-generative-ai models
/// side by side; the committed catalog snapshot, D14, is the dispatch data).
/// E5S6 slice c: `typesafe` joins the table — its single model family is
/// the System One classifier wire, routed by the same per-model dispatch.
const GATEWAY_PROVIDERS: [&str; 5] = [
    "fireworks",
    "opencode",
    "opencode-go",
    "typesafe",
    "vercel-ai-gateway",
];

/// True for the E5S6 slice-b gateways (per-model wire-API dispatch);
/// single-API providers keep the provider-name dispatch.
pub fn is_gateway_provider(name: &str) -> bool {
    GATEWAY_PROVIDERS.contains(&name)
}

/// E5S6 slice b: per-model API dispatch for a gateway provider. The model's
/// bundled-catalog entry selects the wire API and carries its base URL;
/// the model's `baseUrl` wins over the provider's per-api base (catalog
/// fact, not policy — `gateway_base`).
fn build_gateway_provider(
    provider: &str,
    model: Option<&str>,
    agent_dir: &std::path::Path,
    api_key_override: Option<&str>,
    wire: &WirePolicy,
) -> Result<Option<ProviderDriver>> {
    // E5S12: the `--api-key` seam (same rule as `build_provider_keyed`).
    let key_for = |provider: &str| -> Result<String> {
        match api_key_override {
            Some(k) => Ok(k.to_string()),
            None => crate::auth::resolve_api_key(provider, agent_dir),
        }
    };
    let model = model.with_context(|| format!("--provider {provider} requires --model <id>"))?;
    let entry = crate::registry::ModelRegistry::bundled()
        .resolve(provider, model)
        .with_context(|| {
            format!(
                "model {provider}/{model} is not in the bundled catalog — the gateway's per-model wire API is unknown"
            )
        })?;
    let key = key_for(provider)?;
    let env_name = format!("{provider}_BASE_URL").to_uppercase();
    let base = std::env::var(env_name).unwrap_or_else(|_| gateway_base(provider, entry));
    let meta = ThinkingMeta::for_model(provider, model);
    let model = model.to_string();
    // E5S13: the wire state from the merged settings + the resolved compat
    // surface.
    let (retry, cache_active) = wire.clone();
    let cache_long = std::env::var("PI_CACHE_RETENTION")
        .map(|v| v == "long")
        .unwrap_or(false);
    let compat = compat::resolve(provider, &model, agent_dir);
    Ok(Some(match entry.api.as_str() {
        "openai-completions" => ProviderDriver::OpenAi(Arc::new(
            OpenAiDriver::new(base, key, model.clone())
                .with_thinking(meta, None)
                .with_retry(retry.clone())
                .with_compat(compat.clone())
                .with_cache(cache_active, cache_long),
        )),
        "anthropic-messages" => ProviderDriver::Anthropic(Arc::new(
            AnthropicDriver::new(base, key, model.clone())
                .with_thinking(meta, None)
                .with_retry(retry.clone())
                .with_compat(compat.clone())
                .with_cache(cache_active, cache_long),
        )),
        "google-generative-ai" => ProviderDriver::Google(Arc::new(
            google::GoogleDriver::new(base, key, model).with_thinking(meta, None).with_retry(retry),
        )),
        // E5S6 slice c: the OpenAI Responses wire (the slice-b typed
        // remainders of opencode/opencode-go, now live).
        "openai-responses" => ProviderDriver::Responses(Arc::new(
            responses::ResponsesDriver::new(base, key, model.clone())
                .with_thinking(meta, None)
                .with_retry(retry.clone())
                .with_compat(compat.clone())
                .with_cache(cache_active, cache_long),
        )),
        // E5S6 slice c: the TypeSafe System One classifier wire (the
        // typesafe provider + the vercel-ai-gateway/opencode classifier
        // models).
        "typesafe-system-one" => ProviderDriver::SystemOne(Arc::new(
            system_one::SystemOneDriver::new(base, key, model).with_retry(retry),
        )),
        // Generic typed bail for any future unknown api value (no catalog
        // model of the 43-set hits it after slice c).
        other => anyhow::bail!(
            "provider {provider} model {model} uses wire API {other:?}, which has no core driver yet (it lands in a later E5S6 slice)"
        ),
    }))
}

/// The gateway base for the model's api: the model's catalog `baseUrl` when
/// present, else the provider's base for that api from the bundled catalog
/// (the first bundled model of the same api — the snapshot carries one base
/// per (provider, api) pair, so no second copy of the URL to drift).
fn gateway_base(provider: &str, entry: &crate::registry::Model) -> String {
    if let Some(b) = entry.base_url.as_deref().filter(|b| !b.trim().is_empty()) {
        return b.to_string();
    }
    crate::registry::ModelRegistry::bundled()
        .models_of(provider)
        .iter()
        .find(|m| m.api == entry.api && m.base_url.as_deref().is_some_and(|b| !b.trim().is_empty()))
        .and_then(|m| m.base_url.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod family_tests {
    use super::*;
    use crate::provider::anthropic::AnthropicDriver;
    use crate::provider::google::GoogleDriver;
    use crate::provider::openai::OpenAiDriver;

    /// E5S13 bug round 1: the default wire state for the build tests.
    fn wire() -> super::WirePolicy {
        (super::RetryPolicy::default(), true)
    }

    #[test]
    fn compat_table_matches_upstream_defaults() {
        assert_eq!(
            compat_family_base("groq"),
            Some("https://api.groq.com/openai/v1")
        );
        assert_eq!(
            compat_family_base("cerebras"),
            Some("https://api.cerebras.ai/v1")
        );
        assert_eq!(
            compat_family_base("deepseek"),
            Some("https://api.deepseek.com"),
            "deepseek base has no /v1 (upstream)"
        );
        assert_eq!(
            compat_family_base("together"),
            Some("https://api.together.ai/v1")
        );
        assert_eq!(
            compat_family_base("huggingface"),
            Some("https://router.huggingface.co/v1")
        );
        assert_eq!(
            compat_family_base("openrouter"),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(
            compat_family_base("openai"),
            Some("https://api.openai.com/v1")
        );
        assert_eq!(compat_family_base("xai"), None);
    }

    #[test]
    fn non_completions_families_are_typed_rejections() {
        assert_eq!(not_supported_v0("xai"), Some("responses"));
        // E5S6 slice c: mistral (conversations) and openai-codex
        // (codex-backend) are reachable now — out of the rejection table.
        assert_eq!(not_supported_v0("mistral"), None);
        assert_eq!(not_supported_v0("openai-codex"), None);
        // E5S6 slice b: minimax(±cn) and the gateways are reachable now —
        // no longer in the typed-rejection table.
        assert_eq!(not_supported_v0("minimax"), None);
        assert_eq!(not_supported_v0("fireworks"), None);
        assert_eq!(not_supported_v0("nope"), None);
    }

    /// Base64url (no padding) of a JWT segment, test-local.
    fn b64url(data: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(A[((n >> 18) & 63) as usize] as char);
            out.push(A[((n >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(A[((n >> 6) & 63) as usize] as char);
            }
            if chunk.len() > 2 {
                out.push(A[(n & 63) as usize] as char);
            }
        }
        out
    }

    /// E5S6 slice c table test: the special wires — mistral
    /// (mistral-conversations) and typesafe (typesafe-system-one) build for
    /// EVERY committed-catalog model with the catalog base URL; the
    /// openai-codex provider builds the codex-backend Responses variant
    /// from a pasted ChatGPT sign-in token (JWT, api-key seam) at the
    /// default chatgpt.com/backend-api base.
    #[test]
    fn e5s6c_special_wire_dispatch_table_matches_catalog_snapshot() {
        let agent_dir =
            std::env::temp_dir().join(format!("pi-rust-e5s6c-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        for p in ["mistral", "typesafe"] {
            std::env::remove_var(format!("{p}_BASE_URL").to_uppercase());
        }
        std::env::remove_var("OPENAI_CODEX_BASE_URL");
        std::env::remove_var("OPENAI_API_KEY");
        std::fs::write(
            agent_dir.join("auth.json"),
            serde_json::json!({
                "mistral": {"type": "api_key", "key": "key-mistral"},
                "typesafe": {"type": "api_key", "key": "key-typesafe"},
            })
            .to_string(),
        )
        .unwrap();
        // mistral: EVERY catalog model → Mistral driver, catalog base URL.
        let cat: Value = serde_json::from_str(
            &std::fs::read_to_string(format!(
                "{}/catalog/data/mistral.json",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap(),
        )
        .unwrap();
        for m in cat["mistral-conversations"].as_object().unwrap().values() {
            let id = m["id"].as_str().unwrap();
            let d = match build_provider("mistral", Some(id), &agent_dir, &wire())
                .unwrap_or_else(|e| panic!("mistral/{id}: {e}"))
            {
                Some(ProviderDriver::Mistral(d)) => d,
                other => panic!("mistral/{id}: expected Mistral, got {other:?}"),
            };
            assert_eq!(d.base_url(), m["baseUrl"].as_str().unwrap(), "mistral/{id}");
        }
        // typesafe: EVERY catalog model → SystemOne driver, catalog base URL.
        let cat: Value = serde_json::from_str(
            &std::fs::read_to_string(format!(
                "{}/catalog/data/typesafe.json",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap(),
        )
        .unwrap();
        for m in cat["typesafe-system-one"].as_object().unwrap().values() {
            let id = m["id"].as_str().unwrap();
            let d = match build_provider("typesafe", Some(id), &agent_dir, &wire())
                .unwrap_or_else(|e| panic!("typesafe/{id}: {e}"))
            {
                Some(ProviderDriver::SystemOne(d)) => d,
                other => panic!("typesafe/{id}: expected SystemOne, got {other:?}"),
            };
            assert_eq!(
                d.base_url(),
                m["baseUrl"].as_str().unwrap(),
                "typesafe/{id}"
            );
        }
        // openai-codex: the api-key seam credential must be a ChatGPT
        // sign-in JWT (chatgpt_account_id claim) — a plain API key is a
        // typed rejection naming the missing credential. (Env-var seam:
        // auth.json shadows env, so no auth.json entry for the provider.)
        std::env::set_var("OPENAI_API_KEY", "sk-not-a-chatgpt-token");
        let err = build_provider("openai-codex", Some("gpt-5.6-luna"), &agent_dir, &wire())
            .unwrap_err()
            .to_string();
        assert!(err.contains("chatgpt_account_id"), "{err}");
        assert!(err.contains("openai-codex"), "{err}");
        // The ChatGPT sign-in token: a 3-part JWT whose payload carries
        // the account claim → codex-backend Responses variant at the
        // default base.
        let payload =
            b64url(br#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct-e5s6c"}}"#);
        let token = format!("{}.{}.sig", b64url(b"{}"), payload);
        std::env::set_var("OPENAI_API_KEY", &token);
        let d = match build_provider("openai-codex", Some("gpt-5.6-luna"), &agent_dir, &wire())
            .unwrap_or_else(|e| panic!("openai-codex: {e}"))
        {
            Some(ProviderDriver::Responses(d)) => d,
            other => panic!("openai-codex: expected Responses, got {other:?}"),
        };
        assert_eq!(d.base_url(), "https://chatgpt.com/backend-api");
        std::env::remove_var("OPENAI_API_KEY");
        let _ = std::fs::remove_dir_all(&agent_dir);
    }

    /// One shared mock per family (sequential: env is process global).
    /// Per-family credential via temp agent-dir auth.json, base URL via the
    /// family's BASE_URL override env.
    #[tokio::test]
    async fn every_compat_family_reaches_mock_completions() {
        let agent_dir = std::env::temp_dir().join(format!("pi-rust-fam-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        let families = [
            "groq",
            "cerebras",
            "deepseek",
            "together",
            "huggingface",
            "openrouter",
        ];
        for p in families {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let sse = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"fam-ok\"}}]}\ndata: [DONE]\n";
            let base = mock::start_mock(mock::sse_response(sse), tx).await;
            let env_name = format!("{p}_BASE_URL").to_uppercase();
            std::fs::write(
                agent_dir.join("auth.json"),
                serde_json::json!({p: {"type": "api_key", "key": format!("key-{p}")}}).to_string(),
            )
            .unwrap();
            std::env::set_var(env_name.as_str(), &base);
            let drv = build_provider(p, Some("any-model"), &agent_dir, &wire())
                .unwrap_or_else(|e| panic!("{p}: {e}"))
                .expect("driver built");
            let turn = drv
                .complete(
                    &[serde_json::json!({"role":"user","content":"hi"})],
                    Box::new(|_: crate::model::StreamDelta| {}),
                )
                .await
                .unwrap_or_else(|e| panic!("{p} complete: {e}"));
            assert_eq!(turn.text.as_deref(), Some("fam-ok"), "{p}");
        }
    }

    // ── E5S6 slice a: the 15 openai-completions catalog providers ────────

    /// The E5S6 slice-a family: provider → one of the committed catalog's
    /// model ids (catalog snapshot is the base-URL source of truth, D14).
    const E5S6A_FAMILY: [(&str, &str); 15] = [
        ("ant-ling", "Ling-2.6-1T"),
        ("baseten", "deepseek-ai/DeepSeek-V4-Flash-0731"),
        ("moonshotai", "kimi-k2.6"),
        ("moonshotai-cn", "kimi-k2.6"),
        ("nvidia", "deepseek-ai/deepseek-v4.1-flash"),
        ("qwen-token-plan", "MiniMax-M2.5"),
        ("qwen-token-plan-cn", "MiniMax-M2.5"),
        ("qwen-token-plan-individual", "deepseek-v4-flash-0731"),
        ("qwen-token-plan-individual-cn", "deepseek-v4-flash-0731"),
        ("xiaomi", "mimo-v2.6-flash"),
        ("xiaomi-token-plan-ams", "mimo-v2.6-flash"),
        ("xiaomi-token-plan-cn", "mimo-v2.6-flash"),
        ("xiaomi-token-plan-sgp", "mimo-v2.6-flash"),
        ("zai", "glm-4.7"),
        ("zai-coding-cn", "glm-4.6v"),
    ];

    /// E5S6 slice a table test: all 15 build through the compat family
    /// (no `not_supported_v0`/unknown-provider bail), the family table's
    /// base URL matches the committed catalog snapshot exactly (a single
    /// provider-wide `baseUrl`), and the catalog's `reasoning` flag lands
    /// in the driver's ThinkingMeta.
    #[test]
    fn e5s6a_compat_table_matches_catalog_snapshot() {
        let agent_dir =
            std::env::temp_dir().join(format!("pi-rust-e5s6a-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        for (p, model) in E5S6A_FAMILY {
            // The committed snapshot (D14): one wire key, one base URL.
            let path = format!("{}/catalog/data/{p}.json", env!("CARGO_MANIFEST_DIR"));
            let cat: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let cat = cat
                .as_object()
                .unwrap_or_else(|| panic!("{p}: catalog file not an object"));
            assert_eq!(cat.len(), 1, "{p}: wire keys: {cat:?}");
            let models = &cat["openai-completions"];
            assert!(models.is_object(), "{p}: not an openai-completions group");
            let mut bases = std::collections::BTreeSet::new();
            for m in models.as_object().unwrap().values() {
                assert_eq!(m["api"], "openai-completions", "{p}");
                bases.insert(m["baseUrl"].as_str().unwrap());
            }
            assert_eq!(bases.len(), 1, "{p}: single provider base, got {bases:?}");
            let base = bases.into_iter().next().unwrap();
            // Family table = the catalog's provider base URL, exactly.
            assert_eq!(compat_family_base(p), Some(base), "{p}");
            assert_eq!(not_supported_v0(p), None, "{p} still typed-rejected");
            assert!(is_builtin_provider(p), "{p} not builtin");
            // Stored api_key credential (the WP-303 path the family uses);
            // no BASE_URL override — the catalog base is the driver's.
            std::fs::write(
                agent_dir.join("auth.json"),
                serde_json::json!({p: {"type": "api_key", "key": format!("key-{p}")}}).to_string(),
            )
            .unwrap();
            let drv = build_provider(p, Some(model), &agent_dir, &wire())
                .unwrap_or_else(|e| panic!("{p}: {e}"))
                .expect("{p}: driver built");
            let ProviderDriver::OpenAi(d) = drv else {
                panic!("{p}: expected the OpenAi (chat/completions) driver");
            };
            // ThinkingMeta::for_model wired from the catalog entry.
            let entry = models
                .as_object()
                .unwrap()
                .values()
                .find(|m| m["id"] == model)
                .unwrap_or_else(|| panic!("{p}/{model} not in the committed catalog"));
            assert_eq!(
                d.meta.reasoning,
                entry["reasoning"].as_bool().unwrap(),
                "{p}/{model}: reasoning flag",
            );
        }
        let _ = std::fs::remove_dir_all(&agent_dir);
    }

    /// E5S6 slice a key-missing path: the typed error names the provider
    /// (the new family resolves like the existing one — stored credential
    /// first, then ambient env; zai/zai-coding-cn alone among the new
    /// fifteen has a mapped env var (ZAI_API_KEY), so a bare moonshotai
    /// run is a credential error, not a keyless request).
    #[test]
    fn e5s6a_missing_key_names_provider() {
        let agent_dir =
            std::env::temp_dir().join(format!("pi-rust-e5s6a-key-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        let err = build_provider("moonshotai", Some("kimi-k2.6"), &agent_dir, &wire())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("moonshotai"),
            "error must name the provider: {err}"
        );
        let _ = std::fs::remove_dir_all(&agent_dir);
    }

    // ── E5S6 slice b: the anthropic-messages family + per-model dispatch ──

    /// E5S6 slice b table test (updated for slice c): EVERY gateway model
    /// in the committed catalog snapshot dispatches by its model `api` —
    /// openai-completions → OpenAi, anthropic-messages → Anthropic,
    /// google-generative-ai → Google, openai-responses → Responses (slice
    /// c), typesafe-system-one → SystemOne (slice c) — with the model's
    /// catalog base URL; an api without a core driver is a typed rejection
    /// naming the wire API (no catalog model hits it after slice c).
    #[test]
    fn e5s6b_gateway_dispatch_table_matches_catalog_snapshot() {
        let agent_dir =
            std::env::temp_dir().join(format!("pi-rust-e5s6b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        for p in GATEWAY_PROVIDERS {
            std::env::remove_var(format!("{p}_BASE_URL").to_uppercase());
        }
        std::fs::write(
            agent_dir.join("auth.json"),
            serde_json::json!({
                "fireworks": {"type": "api_key", "key": "key-fireworks"},
                "opencode": {"type": "api_key", "key": "key-opencode"},
                "opencode-go": {"type": "api_key", "key": "key-opencode-go"},
                "typesafe": {"type": "api_key", "key": "key-typesafe"},
                "vercel-ai-gateway": {"type": "api_key", "key": "key-vercel-ai-gateway"},
            })
            .to_string(),
        )
        .unwrap();
        for p in GATEWAY_PROVIDERS {
            let path = format!("{}/catalog/data/{p}.json", env!("CARGO_MANIFEST_DIR"));
            let cat: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            for (api, models) in cat.as_object().unwrap() {
                for m in models.as_object().unwrap().values() {
                    let id = m["id"].as_str().unwrap();
                    let expect_base = m["baseUrl"].as_str().unwrap_or("");
                    match api.as_str() {
                        "openai-completions" => {
                            let d = match build_provider(p, Some(id), &agent_dir, &wire())
                                .unwrap_or_else(|e| panic!("{p}/{id}: {e}"))
                            {
                                Some(ProviderDriver::OpenAi(d)) => d,
                                other => panic!("{p}/{id}: expected OpenAi, got {other:?}"),
                            };
                            assert_eq!(d.base_url(), expect_base, "{p}/{id}");
                        }
                        "anthropic-messages" => {
                            let d = match build_provider(p, Some(id), &agent_dir, &wire())
                                .unwrap_or_else(|e| panic!("{p}/{id}: {e}"))
                            {
                                Some(ProviderDriver::Anthropic(d)) => d,
                                other => panic!("{p}/{id}: expected Anthropic, got {other:?}"),
                            };
                            assert_eq!(d.base_url(), expect_base, "{p}/{id}");
                        }
                        "google-generative-ai" => {
                            let d = match build_provider(p, Some(id), &agent_dir, &wire())
                                .unwrap_or_else(|e| panic!("{p}/{id}: {e}"))
                            {
                                Some(ProviderDriver::Google(d)) => d,
                                other => panic!("{p}/{id}: expected Google, got {other:?}"),
                            };
                            assert_eq!(d.base_url(), expect_base, "{p}/{id}");
                        }
                        // E5S6 slice c: the OpenAI Responses wire (the
                        // slice-b typed remainders of opencode/opencode-go).
                        "openai-responses" => {
                            let d = match build_provider(p, Some(id), &agent_dir, &wire())
                                .unwrap_or_else(|e| panic!("{p}/{id}: {e}"))
                            {
                                Some(ProviderDriver::Responses(d)) => d,
                                other => panic!("{p}/{id}: expected Responses, got {other:?}"),
                            };
                            assert_eq!(d.base_url(), expect_base, "{p}/{id}");
                        }
                        // E5S6 slice c: the TypeSafe System One classifier
                        // wire (typesafe provider + the gateway classifier
                        // models).
                        "typesafe-system-one" => {
                            let d = match build_provider(p, Some(id), &agent_dir, &wire())
                                .unwrap_or_else(|e| panic!("{p}/{id}: {e}"))
                            {
                                Some(ProviderDriver::SystemOne(d)) => d,
                                other => panic!("{p}/{id}: expected SystemOne, got {other:?}"),
                            };
                            assert_eq!(d.base_url(), expect_base, "{p}/{id}");
                        }
                        // Generic typed bail for any future unknown api
                        // value — no catalog model of the 43-set reaches
                        // it after slice c (kept for the contract).
                        _ => {
                            let err = build_provider(p, Some(id), &agent_dir, &wire())
                                .unwrap_err()
                                .to_string();
                            assert!(err.contains(api), "{p}/{id}: names the wire: {err}");
                            assert!(err.contains(p) && err.contains(id), "{p}/{id}: {err}");
                            assert!(!err.contains("unknown provider"), "{p}/{id}: {err}");
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&agent_dir);
    }

    /// E5S6 slice b table test: minimax / minimax-cn build through the
    /// Anthropic-compatible driver for EVERY committed-catalog model, the
    /// provider's catalog base URL, and the catalog's reasoning flag.
    #[test]
    fn e5s6b_minimax_family_table_matches_catalog_snapshot() {
        let agent_dir =
            std::env::temp_dir().join(format!("pi-rust-e5s6b-mm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        for p in ["minimax", "minimax-cn"] {
            std::env::remove_var(format!("{p}_BASE_URL").to_uppercase());
        }
        std::fs::write(
            agent_dir.join("auth.json"),
            serde_json::json!({
                "minimax": {"type": "api_key", "key": "key-minimax"},
                "minimax-cn": {"type": "api_key", "key": "key-minimax-cn"},
            })
            .to_string(),
        )
        .unwrap();
        for p in ["minimax", "minimax-cn"] {
            let path = format!("{}/catalog/data/{p}.json", env!("CARGO_MANIFEST_DIR"));
            let cat: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let models = &cat["anthropic-messages"];
            assert!(models.is_object(), "{p}: not an anthropic-messages group");
            for m in models.as_object().unwrap().values() {
                let id = m["id"].as_str().unwrap();
                assert_eq!(m["api"], "anthropic-messages", "{p}/{id}");
                let drv = build_provider(p, Some(id), &agent_dir, &wire())
                    .unwrap_or_else(|e| panic!("{p}/{id}: {e}"))
                    .expect("driver built");
                let d = match drv {
                    ProviderDriver::Anthropic(d) => d,
                    other => panic!("{p}/{id}: expected Anthropic, got {other:?}"),
                };
                assert_eq!(d.base_url(), m["baseUrl"].as_str().unwrap(), "{p}/{id}");
                assert_eq!(
                    d.meta.reasoning,
                    m["reasoning"].as_bool().unwrap_or(false),
                    "{p}/{id}: reasoning flag",
                );
            }
        }
        let _ = std::fs::remove_dir_all(&agent_dir);
    }

    /// E5S6 slice b key-missing path: the typed error names the provider
    /// (minimax has a mapped env var, so remove it for the hermetic case).
    #[test]
    fn e5s6b_missing_key_names_provider() {
        let agent_dir =
            std::env::temp_dir().join(format!("pi-rust-e5s6b-key-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::env::remove_var("MINIMAX_API_KEY");
        let err = build_provider("minimax", Some("MiniMax-M2.7"), &agent_dir, &wire())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("minimax"),
            "error must name the provider: {err}"
        );
        let _ = std::fs::remove_dir_all(&agent_dir);
    }

    // ── E5S2: thinking-level wire parameters ───────────────────────────────

    fn meta(
        reasoning: bool,
        tlm: Option<serde_json::Value>,
        max_tokens: Option<u64>,
    ) -> ThinkingMeta {
        ThinkingMeta {
            reasoning,
            level_map: tlm,
            max_tokens,
        }
    }

    #[test]
    fn e5s2_default_budgets_and_clamp() {
        assert_eq!(thinking_budget("minimal"), 1024);
        assert_eq!(thinking_budget("low"), 2048);
        assert_eq!(thinking_budget("medium"), 8192);
        assert_eq!(thinking_budget("high"), 16384);
        // xhigh/max clamp to the high budget (upstream clampReasoning)
        assert_eq!(thinking_budget("xhigh"), 16384);
        assert_eq!(thinking_budget("max"), 16384);
    }

    #[test]
    fn e5s2_openai_fields_level_off_and_noop() {
        let tlm = json!({"off": "minimal", "high": "high"});
        let m = meta(true, Some(tlm.clone()), None);
        // level set: thinkingLevelMap wins, then identity
        let f = openai_thinking_fields(&m, Some("high"), &Compat::default()).unwrap();
        assert_eq!(f, vec![("reasoning_effort".into(), json!("high"))]);
        let f = openai_thinking_fields(&m, Some("low"), &Compat::default()).unwrap();
        assert_eq!(f, vec![("reasoning_effort".into(), json!("low"))]);
        // level off: the tlm `off` mapping is sent when it is a string
        let f = openai_thinking_fields(&m, None, &Compat::default()).unwrap();
        assert_eq!(f, vec![("reasoning_effort".into(), json!("minimal"))]);
        // tlm off = null: no field at all
        let m2 = meta(true, Some(json!({"off": null})), None);
        assert!(openai_thinking_fields(&m2, None, &Compat::default()).is_none());
        // non-reasoning model: typed no-op
        let m3 = meta(false, Some(tlm), None);
        assert!(openai_thinking_fields(&m3, Some("high"), &Compat::default()).is_none());
        assert!(openai_thinking_fields(&m3, None, &Compat::default()).is_none());
    }

    /// E5S13 bug round 1: `Some("off")` — the level every "off" path puts
    /// on the driver slot (`--thinking off`, `defaultThinkingLevel`, RPC/TUI
    /// set + cycle) — must produce the OFF wire shape for every
    /// `thinkingFormat` branch: identical to `None`, never an
    /// enabled/adaptive thinking field.
    #[test]
    fn e5s13_bug_round1_off_level_is_off_for_every_format() {
        let m = meta(true, Some(json!({"off": "none", "high": "high"})), None);
        for fmt in [
            "openai",
            "openrouter",
            "deepseek",
            "together",
            "baseten",
            "zai",
            "qwen",
            "chat-template",
            "qwen-chat-template",
            "string-thinking",
            "ant-ling",
        ] {
            let compat: Compat = serde_json::from_value(json!({"thinkingFormat": fmt})).unwrap();
            let off = openai_thinking_fields(&m, Some("off"), &compat);
            let none = openai_thinking_fields(&m, None, &compat);
            assert_eq!(off, none, "format {fmt}: Some(\"off\") must equal None");
        }
        // The zai shape the review reproduced: disabled, no effort field.
        let compat: Compat = serde_json::from_value(json!({"thinkingFormat": "zai"})).unwrap();
        let f = openai_thinking_fields(&m, Some("off"), &compat).unwrap();
        assert_eq!(
            f,
            vec![(
                "thinking".into(),
                json!({"type": "disabled", "clear_thinking": false})
            )]
        );
        // Sanity: a real level still enables (the filter is "off"-only).
        let f = openai_thinking_fields(&m, Some("high"), &compat).unwrap();
        assert_eq!(f[0].1["type"], json!("enabled"));
    }

    #[test]
    fn e5s2_google_discrete_level_model_ids() {
        // discrete thinkingLevel wire
        for id in [
            "gemini-3-flash-preview",
            "gemini-3.1-pro-preview",
            "gemini-3.8-flash",
            "gemini-4-argon",
            "gemini-9-something",
            "gemini-flash-latest",
            "gemini-flash-lite-latest",
            "gemma-4-12b",
            "gemma4-27b",
        ] {
            assert!(uses_google_thinking_level(id), "{id}");
        }
        // thinkingBudget wire
        for id in [
            "gemini-2.5-pro",
            "gemini-2.0-flash",
            "gemma-3-27b",
            "gemini-3-deep-research",
        ] {
            assert!(!uses_google_thinking_level(id), "{id}");
        }
    }

    #[test]
    fn e5s2_bedrock_fields_by_model_family() {
        // budget-based Claude (not on the adaptive id list)
        let m = meta(true, None, None);
        let f = bedrock_thinking_fields(
            &m,
            "anthropic.claude-sonnet-4-20250514-v2:0",
            Some("medium"),
        )
        .unwrap();
        assert_eq!(
            f,
            vec![
                (
                    "thinking".into(),
                    json!({"type": "enabled", "budget_tokens": 8192, "display": "summarized"})
                ),
                (
                    "anthropic_beta".into(),
                    json!("interleaved-thinking-2025-05-14")
                ),
            ]
        );
        // xhigh clamps to the high budget
        let f =
            bedrock_thinking_fields(&m, "anthropic.claude-sonnet-4-20250514-v2:0", Some("xhigh"))
                .unwrap();
        assert_eq!(f[0].1["budget_tokens"], 16384);
        // adaptive Claude (opus-4-8 on the pinned id list)
        let f =
            bedrock_thinking_fields(&m, "anthropic.claude-opus-4-8-v1:0", Some("medium")).unwrap();
        assert_eq!(f[0].1["type"], "adaptive");
        assert_eq!(f[1].1["effort"], "medium");
        // adaptive + thinkingLevelMap: the map wins for the effort
        let m2 = meta(true, Some(json!({"medium": "low"})), None);
        let f =
            bedrock_thinking_fields(&m2, "anthropic.claude-opus-4-8-v1:0", Some("medium")).unwrap();
        assert_eq!(f[1].1["effort"], "low");
        // gpt-5.x: nested reasoning.effort, minimal maps to low
        let f = bedrock_thinking_fields(&m, "openai.gpt-5", Some("minimal")).unwrap();
        assert_eq!(f, vec![("reasoning".into(), json!({"effort": "low"}))]);
        let f = bedrock_thinking_fields(&m, "openai.gpt-5", Some("max")).unwrap();
        assert_eq!(f[0].1["effort"], "max");
        // gpt-oss: flat reasoning_effort, max clamps to high
        let f = bedrock_thinking_fields(&m, "openai.gpt-oss-120b", Some("max")).unwrap();
        assert_eq!(f, vec![("reasoning_effort".into(), json!("high"))]);
        // gpt-oss must win over the generic gpt- branch
        assert_eq!(f[0].0, "reasoning_effort");
        // unknown model family: typed no-op
        assert!(bedrock_thinking_fields(&m, "meta.llama-4", Some("high")).is_none());
        // level off / non-reasoning: typed no-op
        assert!(bedrock_thinking_fields(&m, "openai.gpt-5", None).is_none());
        assert!(
            bedrock_thinking_fields(&meta(false, None, None), "openai.gpt-5", Some("high"))
                .is_none()
        );
    }

    #[test]
    fn e5s2_effort_mapping_and_candidates() {
        let m = meta(true, None, None);
        assert_eq!(map_thinking_level_to_effort(&m, "minimal"), "low");
        assert_eq!(map_thinking_level_to_effort(&m, "low"), "low");
        assert_eq!(map_thinking_level_to_effort(&m, "medium"), "medium");
        assert_eq!(map_thinking_level_to_effort(&m, "xhigh"), "high");
        let m2 = meta(true, Some(json!({"xhigh": "native-xhigh"})), None);
        assert_eq!(map_thinking_level_to_effort(&m2, "xhigh"), "native-xhigh");
        // candidates: dot/underscore/colon/whitespace normalize to dash
        let c = bedrock_model_candidates("Claude.Sonnet_4.6:preview");
        assert!(c.iter().any(|s| s == "claude-sonnet-4-6-preview"));
        assert!(supports_adaptive_thinking(
            "us.anthropic.claude-sonnet-4-6-v1:0"
        ));
        assert!(!supports_adaptive_thinking(
            "anthropic.claude-sonnet-4-5-v1:0"
        ));
    }

    /// E5S2 e2e (wire): an OpenAI-family driver sends `reasoning_effort` for
    /// the active level, honors `set_thinking_level` mid-life through the
    /// shared slot, and sends nothing for non-reasoning models.
    #[tokio::test]
    async fn e5s2_openai_driver_request_body_per_level() {
        let ok = mock::sse_response(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: [DONE]\n\n",
        ));
        let tlm = json!({"off": null, "medium": "medium", "high": "high"});
        let m = meta(true, Some(tlm), None);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(ok.clone(), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "gpt-5".into())
            .with_thinking(m, Some("medium".into()));
        d.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(body["reasoning_effort"], "medium", "level medium: {body}");

        // mid-life level change travels through the shared slot into a
        // swapped-in driver (same Arc) — the set_model_apply path.
        d.set_thinking_level(Some("high"));
        let (tx2, mut rx2) = tokio::sync::mpsc::channel(1);
        let base2 = mock::start_mock(ok.clone(), tx2).await;
        let mut d2 = OpenAiDriver::new(base2, "k".into(), "gpt-5".into());
        d2.meta = d.meta.clone();
        d2.thinking = d.thinking.clone();
        d2.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx2.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(
            body["reasoning_effort"], "high",
            "after set_thinking_level: {body}"
        );

        // level off: no thinking field (tlm off = null)
        d.set_thinking_level(None);
        let (tx3, mut rx3) = tokio::sync::mpsc::channel(1);
        let base3 = mock::start_mock(ok.clone(), tx3).await;
        let mut d3 = OpenAiDriver::new(base3, "k".into(), "gpt-5".into());
        d3.meta = d.meta.clone();
        d3.thinking = d.thinking.clone();
        d3.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx3.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert!(body.get("reasoning_effort").is_none(), "off: {body}");

        // non-reasoning model: typed no-op even with a level
        let (tx4, mut rx4) = tokio::sync::mpsc::channel(1);
        let base4 = mock::start_mock(ok, tx4).await;
        let d4 = OpenAiDriver::new(base4, "k".into(), "gpt-4o-mini".into())
            .with_thinking(meta(false, None, None), Some("high".into()));
        d4.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx4.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert!(
            body.get("reasoning_effort").is_none(),
            "non-reasoning: {body}"
        );
    }

    /// E5S2 e2e (wire): the Anthropic driver sends the budget-based
    /// `thinking` block + the adjusted `max_tokens` (upstream
    /// `adjustMaxTokensForThinking`), and nothing when the level is off.
    #[tokio::test]
    async fn e5s2_anthropic_driver_thinking_block_and_max_tokens() {
        let sse = concat!(
            "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            "event: content_block_stop\ndata: {\"index\":0}\n\n",
            "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
        );
        // level medium: budget 8192; max_tokens = min(4096 + 8192, 65536)
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = AnthropicDriver::new(base, "k".into(), "claude-sonnet-4-5".into())
            .with_thinking(meta(true, None, Some(65536)), Some("medium".into()));
        d.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 8192}),
            "{body}"
        );
        assert_eq!(body["max_tokens"], 4096 + 8192, "{body}");

        // small model ceiling: the budget clamps so MIN_ANSWER_TOKENS room
        // remains (max_tokens 4096 → budget 3072 for level high)
        let (tx2, mut rx2) = tokio::sync::mpsc::channel(1);
        let base2 = mock::start_mock(mock::sse_response(sse), tx2).await;
        let d2 = AnthropicDriver::new(base2, "k".into(), "claude-sonnet-4-5".into())
            .with_thinking(meta(true, None, Some(4096)), Some("high".into()));
        d2.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx2.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(body["max_tokens"], 4096, "{body}");
        assert_eq!(body["thinking"]["budget_tokens"], 3072, "{body}");

        // level off: no thinking block, plain max_tokens
        let (tx3, mut rx3) = tokio::sync::mpsc::channel(1);
        let base3 = mock::start_mock(mock::sse_response(sse), tx3).await;
        let d3 = AnthropicDriver::new(base3, "k".into(), "claude-sonnet-4-5".into())
            .with_thinking(meta(true, None, Some(65536)), None);
        d3.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx3.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert!(body.get("thinking").is_none(), "off: {body}");
        assert_eq!(body["max_tokens"], 4096, "{body}");
    }

    /// E5S2 e2e (wire): the Google driver sends `thinkingBudget` (older
    /// Gemini) or the discrete `thinkingLevel` (Gemini 3+/Gemma 4), honoring
    /// the model's `thinkingLevelMap`.
    #[tokio::test]
    async fn e5s2_google_driver_thinking_config() {
        let sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        // budget wire: gemini-2.5-pro, level high → 16384
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = GoogleDriver::new(base, "k".into(), "gemini-2.5-pro".into())
            .with_thinking(meta(true, None, None), Some("high".into()));
        d.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(
            body["generationConfig"],
            json!({"thinkingConfig": {"thinkingBudget": 16384}}),
            "{body}"
        );

        // discrete wire: gemini-3-flash-preview, level high → "HIGH"
        let (tx2, mut rx2) = tokio::sync::mpsc::channel(1);
        let base2 = mock::start_mock(mock::sse_response(sse), tx2).await;
        let d2 = GoogleDriver::new(base2, "k".into(), "gemini-3-flash-preview".into())
            .with_thinking(meta(true, None, None), Some("high".into()));
        d2.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx2.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(
            body["generationConfig"],
            json!({"thinkingConfig": {"thinkingLevel": "HIGH"}}),
            "{body}"
        );

        // discrete wire + thinkingLevelMap: the model map wins (high → medium)
        let (tx3, mut rx3) = tokio::sync::mpsc::channel(1);
        let base3 = mock::start_mock(mock::sse_response(sse), tx3).await;
        let d3 = GoogleDriver::new(base3, "k".into(), "gemini-3-flash-preview".into())
            .with_thinking(
                meta(true, Some(json!({"high": "medium"})), None),
                Some("high".into()),
            );
        d3.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx3.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(
            body["generationConfig"],
            json!({"thinkingConfig": {"thinkingLevel": "MEDIUM"}}),
            "{body}"
        );

        // level off: no generationConfig at all
        let (tx4, mut rx4) = tokio::sync::mpsc::channel(1);
        let base4 = mock::start_mock(mock::sse_response(sse), tx4).await;
        let d4 = GoogleDriver::new(base4, "k".into(), "gemini-2.5-pro".into())
            .with_thinking(meta(true, None, None), None);
        d4.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx4.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert!(body.get("generationConfig").is_none(), "off: {body}");
    }
}
