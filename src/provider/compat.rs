//! E5S13: the typed provider compatibility surface — upstream
//! `models-configuration.md` §Compatibility, the subset pi-rust honors.
//!
//! The surface is DATA: a typed per-provider/per-model flag set resolved
//! from (1) the bundled catalog entry's `compat` (the generated catalog
//! defaults), (2) the models.json provider-level `compat`, and (3) the
//! models.json model-level `compat` — model values override provider values
//! per field, provider values override the catalog defaults (upstream
//! `getCompat` layering). Drivers interpret the flags; the flags never
//! rewrite the wire beyond what upstream does with them.
//!
//! Honored in the drivers (E5S13):
//! - `thinkingFormat` — the OpenAI-completions thinking wire variants
//!   (openai-completions driver).
//! - `supportsMidConvoSystemMessages` — later system messages collapse into
//!   the leading system message when false (upstream `collapseSystemMessages`
//!   folds the texts with "\n\n"; the leading message leads).
//! - `cacheControlFormat: "anthropic"` — Anthropic-style `cache_control`
//!   markers on the OpenAI-completions wire (system, last tool, last
//!   conversation message — upstream `applyAnthropicCacheControl`).
//! - `sendSessionAffinityHeaders` + `sessionAffinityFormat` — session-affinity
//!   headers from the session id (upstream `createClient`).
//! - `promptCacheKeyMode` + `supportsLongCacheRetention` — `prompt_cache_key`
//!   / `prompt_cache_retention` request fields (upstream `buildParams`).
//! - Anthropic wire: cache_control markers (+ `supportsCacheControlOnTools`),
//!   long-retention `ttl`, session-affinity headers, `forceAdaptiveThinking`.
//!
//! Typed no-ops (documented — the wire has no v0 counterpart):
//! - `supportsStrictMode` / `supportsStrictTools` — upstream applies `strict`
//!   only to tools with JSON-schema constrained sampling; pi-rust v0 has no
//!   constrained-sampling tools, so no tool ever carries `strict`.
//! - `supportsOpenAIGrammarTools` — grammar-constrained tools do not exist in
//!   v0; tools are always plain function tools (upstream falls back to them
//!   when the flag is false).
//! - `supportsFinishReason` — response-side: when false upstream infers
//!   stop/toolUse at stream end, which is what the v0 drivers already do
//!   (the v0 `AssistantTurn` carries no stop reason to infer into).
//! - `supportsTemperature` (anthropic) — parsed data; v0 sends no Anthropic
//!   temperature (no producer: upstream's is SDK-level `options.temperature`).
//!
//! Not modeled (parsed-and-ignored, forward compat): the remaining upstream
//! compat fields (`supportsStore`, `maxTokensField`, `zaiToolStream`,
//! `openRouterRouting`, `supportsMessageThreads`, `allowedFallbackModels`, …)
//! stay catalog/config data until a later story consumes them (E5S7 owns the
//! rest of the models.json field surface).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Upstream `compat.thinkingFormat` (openai-completions wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingFormat {
    /// `reasoning_effort` (the OpenAI default wire).
    Openai,
    /// Nested `reasoning: {effort}` (OpenRouter).
    Openrouter,
    /// `thinking: {type}` + `reasoning_effort` (DeepSeek).
    Deepseek,
    /// `reasoning: {enabled}` + `reasoning_effort` (Together).
    Together,
    /// `chat_template_args` + `reasoning_effort` (Baseten).
    Baseten,
    /// `thinking: {type: enabled|disabled, clear_thinking}` (z.ai).
    Zai,
    /// Top-level `enable_thinking` (Qwen).
    Qwen,
    /// Configurable `chat_template_kwargs` (chat-template).
    ChatTemplate,
    /// `chat_template_kwargs: {enable_thinking, preserve_thinking}` (Qwen).
    QwenChatTemplate,
    /// Top-level `thinking` string (string-thinking).
    StringThinking,
    /// `reasoning: {effort}` only when the mapped effort is non-null (Ant Ling).
    AntLing,
}

/// Upstream `compat.sessionAffinityFormat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionAffinityFormat {
    /// `session_id` + `x-client-request-id` + `x-session-affinity` (OpenAI).
    Openai,
    /// `x-client-request-id` + `x-session-affinity` (OpenAI, no session_id).
    OpenaiNosession,
    /// `x-session-id` (OpenRouter).
    Openrouter,
}

/// Upstream `compat.promptCacheKeyMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptCacheKeyMode {
    /// Send to api.openai.com, or with long retention when supported.
    Auto,
    /// Send whenever caching is active (compatible proxies).
    Enabled,
    /// Never send (proxies that reject the field).
    Disabled,
}

/// Upstream `compat.cacheControlFormat` — the only defined value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheControlFormat {
    /// Anthropic-style `cache_control` markers.
    Anthropic,
}

/// The typed compat flag set (E5S13). Every field is an override: `None`
/// falls back to the layer below (model → provider → catalog default).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Compat {
    /// OpenAI-completions thinking wire variant.
    pub thinking_format: Option<ThinkingFormat>,
    /// The wire accepts `reasoning_effort` (auto-detected from URL upstream;
    /// unset = true). Gates the effort additions of the thinking formats.
    pub supports_reasoning_effort: Option<bool>,
    /// `strict` tool schemas — OpenAI-completions/responses/bedrock/mistral
    /// (typed no-op in v0: no constrained-sampling tools).
    pub supports_strict_mode: Option<bool>,
    /// `strict` tool schemas — anthropic-messages (typed no-op in v0).
    pub supports_strict_tools: Option<bool>,
    /// OpenAI custom tools with Lark/regex grammars (typed no-op in v0).
    pub supports_openai_grammar_tools: Option<bool>,
    /// System/developer messages accepted after the conversation started;
    /// false (default) folds later system messages into the leading one.
    pub supports_mid_convo_system_messages: Option<bool>,
    /// Cache-control convention for prompt caching on the completions wire.
    pub cache_control_format: Option<CacheControlFormat>,
    /// Anthropic: `cache_control` markers on tool definitions.
    pub supports_cache_control_on_tools: Option<bool>,
    /// Send session-affinity headers from the session id.
    pub send_session_affinity_headers: Option<bool>,
    /// Session-affinity header format.
    pub session_affinity_format: Option<SessionAffinityFormat>,
    /// `prompt_cache_key` request-field policy (completions/responses wires).
    pub prompt_cache_key_mode: Option<PromptCacheKeyMode>,
    /// Long prompt-cache retention (`prompt_cache_retention: "24h"` /
    /// Anthropic `cache_control.ttl: "1h"`).
    pub supports_long_cache_retention: Option<bool>,
    /// Streamed responses carry `finish_reason` (typed no-op in v0 — see
    /// the module docs).
    pub supports_finish_reason: Option<bool>,
    /// Anthropic: the model accepts the `temperature` request field.
    pub supports_temperature: Option<bool>,
    /// Anthropic: force adaptive thinking (`thinking.type: adaptive` +
    /// `output_config.effort`) instead of budget-based thinking.
    pub force_adaptive_thinking: Option<bool>,
    /// `chat_template_kwargs` for the `chat-template` thinking format
    /// (`$var` entries: `thinking.enabled` / `thinking.effort` /
    /// `thinking.budget`).
    pub chat_template_kwargs: Option<Value>,
    /// `chat_template_args` for the `baseten` thinking format (same `$var`
    /// semantics).
    pub chat_template_args: Option<Value>,
}

impl Compat {
    /// Per-field override merge: `over` wins where set, `base` fills the
    /// rest (upstream `getCompat`: model values override provider values per
    /// field). The nested `chat_template_*` objects merge per key —
    /// upstream `mergeCompat` does `{...baseValue, ...overrideValue}` for
    /// them (E5S7 bug round 1 LOW 5: wholesale replacement silently dropped
    /// the base's keys inside the object).
    pub fn merge(base: Option<&Compat>, over: Option<&Compat>) -> Compat {
        macro_rules! pick {
            ($get:expr) => {
                over.and_then($get).or_else(|| base.and_then($get))
            };
        }
        Compat {
            thinking_format: pick!(|c: &Compat| c.thinking_format),
            supports_reasoning_effort: pick!(|c: &Compat| c.supports_reasoning_effort),
            supports_strict_mode: pick!(|c: &Compat| c.supports_strict_mode),
            supports_strict_tools: pick!(|c: &Compat| c.supports_strict_tools),
            supports_openai_grammar_tools: pick!(|c: &Compat| c.supports_openai_grammar_tools),
            supports_mid_convo_system_messages: pick!(
                |c: &Compat| c.supports_mid_convo_system_messages
            ),
            cache_control_format: pick!(|c: &Compat| c.cache_control_format),
            supports_cache_control_on_tools: pick!(|c: &Compat| c.supports_cache_control_on_tools),
            send_session_affinity_headers: pick!(|c: &Compat| c.send_session_affinity_headers),
            session_affinity_format: pick!(|c: &Compat| c.session_affinity_format),
            prompt_cache_key_mode: pick!(|c: &Compat| c.prompt_cache_key_mode),
            supports_long_cache_retention: pick!(|c: &Compat| c.supports_long_cache_retention),
            supports_finish_reason: pick!(|c: &Compat| c.supports_finish_reason),
            supports_temperature: pick!(|c: &Compat| c.supports_temperature),
            force_adaptive_thinking: pick!(|c: &Compat| c.force_adaptive_thinking),
            chat_template_kwargs: merge_json_object(
                base.and_then(|c| c.chat_template_kwargs.as_ref()),
                over.and_then(|c| c.chat_template_kwargs.as_ref()),
            ),
            chat_template_args: merge_json_object(
                base.and_then(|c| c.chat_template_args.as_ref()),
                over.and_then(|c| c.chat_template_args.as_ref()),
            ),
        }
    }

    /// The effective mid-convo system-message support (default false —
    /// upstream `resolveTranscript`).
    pub fn mid_convo_system_messages(&self) -> bool {
        self.supports_mid_convo_system_messages.unwrap_or(false)
    }

    /// The effective long-cache-retention support (default false on the
    /// completions wire; the anthropic/responses wires default true upstream
    /// — callers pass the API default in).
    pub fn long_cache_retention_or(&self, default: bool) -> bool {
        self.supports_long_cache_retention.unwrap_or(default)
    }
}

/// Upstream `OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH`
/// (`openai-prompt-cache.ts`): the cache key is the session id, clamped.
pub const PROMPT_CACHE_KEY_MAX_CHARS: usize = 64;

/// E5S7 bug round 1 (LOW 5): the nested-object merge of `Compat::merge` —
/// upstream `mergeCompat` spreads the two values per key
/// (`{...baseValue, ...overrideValue}`) for its nested compat fields.
/// Both sides objects → per-key union (the override wins shared keys);
/// otherwise `over` wins where set, else `base` (the per-field rule —
/// upstream's top-level `{...base, ...override}` spread has the same shape
/// for non-object values).
fn merge_json_object(base: Option<&Value>, over: Option<&Value>) -> Option<Value> {
    match (base, over) {
        (Some(b), Some(o)) if b.is_object() && o.is_object() => {
            let mut out = b.as_object().cloned().unwrap_or_default();
            if let Some(om) = o.as_object() {
                for (k, v) in om {
                    out.insert(k.clone(), v.clone());
                }
            }
            Some(Value::Object(out))
        }
        _ => over.or(base).cloned(),
    }
}

/// Clamp the session id the way upstream `clampOpenAIPromptCacheKey` does
/// (first 64 chars; `None` stays `None`).
pub fn clamp_prompt_cache_key(session_id: Option<&str>) -> Option<String> {
    let s = session_id?;
    Some(s.chars().take(PROMPT_CACHE_KEY_MAX_CHARS).collect())
}

/// The session-affinity headers for a format (upstream `createClient`,
/// openai-completions branch): the `(name, value)` pairs to add to the
/// request.
pub fn affinity_headers(
    format: SessionAffinityFormat,
    session_id: &str,
) -> Vec<(&'static str, String)> {
    let sid = session_id.to_string();
    match format {
        SessionAffinityFormat::Openai => vec![
            ("session_id", sid.clone()),
            ("x-client-request-id", sid.clone()),
            ("x-session-affinity", sid),
        ],
        SessionAffinityFormat::OpenaiNosession => vec![
            ("x-client-request-id", sid.clone()),
            ("x-session-affinity", sid),
        ],
        SessionAffinityFormat::Openrouter => vec![("x-session-id", sid)],
    }
}

/// Resolve the effective compat for `(provider, model)`: the bundled
/// catalog entry's `compat` as base, overlaid per field by the models.json
/// provider-level `compat`, then the models.json model-level `compat`,
/// then the models.json `modelOverrides` compat (upstream layering —
/// `applyModelOverride` merges `override.compat` on top of the model's;
/// E5S7 bug round 1 MED 3: the override layer was missing here, so
/// `modelOverrides.compat` never reached any wire — the registry's merged
/// `Model.compat` is data the drivers never read). A missing/malformed
/// models.json contributes nothing (the E3S1 rule — the run continues with
/// the catalog).
pub fn resolve(provider: &str, model: &str, agent_dir: &std::path::Path) -> Compat {
    let base = crate::registry::ModelRegistry::bundled()
        .resolve(provider, model)
        .and_then(|m| m.compat.as_ref());
    let mj = crate::models_json::load(agent_dir).unwrap_or_default();
    let prov_compat = mj.provider(provider).and_then(|p| p.compat.as_ref());
    let model_compat = mj.model(provider, model).and_then(|m| m.compat.as_ref());
    let override_compat = mj
        .provider(provider)
        .and_then(|p| p.model_overrides.as_ref())
        .and_then(|o| o.get(model))
        .and_then(|o| o.compat.as_ref());
    let catalog_plus_provider = Compat::merge(base, prov_compat);
    let with_model = Compat::merge(Some(&catalog_plus_provider), model_compat);
    Compat::merge(Some(&with_model), override_compat)
}

/// Fold every system message's text into the leading system message
/// (upstream `collapseSystemMessages` + `getCurrentSystemMessage`: the texts
/// join with "\n\n", the leading message leads, later system messages are
/// dropped from the list). Non-system messages keep their order; the `None`
/// case (no system message at all) returns the conversation untouched.
pub fn collapse_system_messages(convo: &[Value]) -> Vec<Value> {
    let texts: Vec<String> = convo
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("system"))
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    let Some(merged) = (!texts.is_empty()).then(|| texts.join("\n\n")) else {
        return convo.to_vec();
    };
    let mut out: Vec<Value> = Vec::with_capacity(convo.len());
    let mut head_done = false;
    for m in convo {
        match m.get("role").and_then(Value::as_str) {
            Some("system") => {
                if head_done {
                    continue; // later system messages fold into the head
                }
                head_done = true;
                let mut head = m.clone();
                head["content"] = json!(merged);
                out.push(head);
            }
            _ => out.push(m.clone()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_is_per_field_model_over_provider_over_catalog() {
        let catalog: Compat =
            serde_json::from_value(json!({"thinkingFormat": "openai", "supportsStrictMode": true}))
                .unwrap();
        let provider: Compat = serde_json::from_value(json!({"thinkingFormat": "zai"})).unwrap();
        let model: Compat = serde_json::from_value(json!({"supportsStrictMode": false})).unwrap();
        let layer1 = Compat::merge(Some(&catalog), Some(&provider));
        let merged = Compat::merge(Some(&layer1), Some(&model));
        assert_eq!(merged.thinking_format, Some(ThinkingFormat::Zai));
        assert_eq!(merged.supports_strict_mode, Some(false));
    }

    /// E5S7 bug round 1 (LOW 5a) regression: the nested `chat_template_*`
    /// compat objects merge per key (upstream `mergeCompat`'s
    /// `{...baseValue, ...overrideValue}` — one level: the named object's
    /// top-level keys merge; a shared key's value replaces wholesale).
    /// Before the fix the WHOLE object was replaced when the override set
    /// it, silently dropping the base's other keys.
    #[test]
    fn merge_chat_template_objects_merge_per_key() {
        let base: Compat = serde_json::from_value(json!({
            "chatTemplateKwargs": {"enable_thinking": true, "preserve_thinking": false}
        }))
        .unwrap();
        let over: Compat = serde_json::from_value(json!({
            "chatTemplateKwargs": {"preserve_thinking": true}
        }))
        .unwrap();
        let merged = Compat::merge(Some(&base), Some(&over));
        let kwargs = merged.chat_template_kwargs.unwrap();
        // The base's `enable_thinking` survives; the shared key takes the
        // override's value (upstream spread: one level, wholesale per key).
        assert_eq!(kwargs["enable_thinking"], json!(true));
        assert_eq!(kwargs["preserve_thinking"], json!(true));
        // One side missing → the other rides unchanged.
        let only_over = Compat::merge(None, Some(&over));
        assert_eq!(
            only_over.chat_template_kwargs,
            Some(json!({"preserve_thinking": true}))
        );
        let only_base = Compat::merge(Some(&base), None);
        assert_eq!(
            only_base.chat_template_kwargs,
            Some(json!({"enable_thinking": true, "preserve_thinking": false}))
        );
    }

    /// E5S7 bug round 1 (MED 3) regression: `modelOverrides.compat` is the
    /// topmost layer of `resolve` — it reaches the wire (before the fix the
    /// override's compat never landed in any driver: the registry's merged
    /// `Model.compat` is data the drivers never read).
    #[test]
    fn resolve_overlays_model_overrides_compat_on_top() {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-compat-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("models.json"),
            r#"{
  "providers": {
    "p": {
      "baseUrl": "http://x",
      "api": "openai-completions",
      "compat": { "thinkingFormat": "openai", "supportsStrictMode": true },
      "models": [{ "id": "m1", "compat": { "thinkingFormat": "zai" } }],
      "modelOverrides": {
        "m1": { "compat": { "thinkingFormat": "deepseek", "supportsStrictMode": false } },
        "other": { "compat": { "thinkingFormat": "qwen" } }
      }
    }
  }
}"#,
        )
        .unwrap();
        // The override wins over the model + provider + catalog layers.
        let c = resolve("p", "m1", &d);
        assert_eq!(c.thinking_format, Some(ThinkingFormat::Deepseek));
        assert_eq!(c.supports_strict_mode, Some(false));
        // An override for a different id does not leak in: m2 has no
        // model-level compat, so the provider layer stands (no override
        // entry for m2 either).
        let c_other = resolve("p", "m2", &d);
        assert_eq!(c_other.thinking_format, Some(ThinkingFormat::Openai));
        assert_eq!(c_other.supports_strict_mode, Some(true));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn collapse_folds_system_texts_into_the_head() {
        let convo = vec![
            json!({"role":"system","content":"HEAD"}),
            json!({"role":"user","content":"u1"}),
            json!({"role":"system","content":"MID"}),
            json!({"role":"assistant","content":"a"}),
        ];
        let out = collapse_system_messages(&convo);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["content"], json!("HEAD\n\nMID"));
        assert_eq!(out[0]["role"], "system");
        assert_eq!(out[1]["role"], "user");
        assert_eq!(out[2]["role"], "assistant");
        // The toolsAdded payload of the head survives the fold.
        let with_tools = vec![
            json!({"role":"system","content":"HEAD","toolsAdded":[{"name":"bash"}]}),
            json!({"role":"system","content":"MID"}),
        ];
        let out2 = collapse_system_messages(&with_tools);
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0]["toolsAdded"][0]["name"], "bash");
    }

    #[test]
    fn cache_key_clamps_to_64_chars() {
        let long = "x".repeat(100);
        assert_eq!(clamp_prompt_cache_key(Some(&long)).unwrap().len(), 64);
        assert_eq!(clamp_prompt_cache_key(Some("abc")).unwrap(), "abc");
        assert_eq!(clamp_prompt_cache_key(None), None);
    }

    #[test]
    fn affinity_headers_per_format() {
        assert_eq!(
            affinity_headers(SessionAffinityFormat::Openai, "s1"),
            vec![
                ("session_id", "s1".into()),
                ("x-client-request-id", "s1".into()),
                ("x-session-affinity", "s1".into())
            ]
        );
        assert_eq!(
            affinity_headers(SessionAffinityFormat::OpenaiNosession, "s1"),
            vec![
                ("x-client-request-id", "s1".into()),
                ("x-session-affinity", "s1".into())
            ]
        );
        assert_eq!(
            affinity_headers(SessionAffinityFormat::Openrouter, "s1"),
            vec![("x-session-id", "s1".into())]
        );
    }
}
