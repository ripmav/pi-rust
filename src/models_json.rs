//! Core-native custom providers from `<agent-dir>/models.json` (WP-1401, E3S1;
//! E5S7: full upstream field surface + wire-API breadth).
//!
//! Upstream parity target: the pinned upstream
//! `packages/coding-agent/src/core/model-config.ts` +
//! `provider-composer.ts` (64a15f4) — the schema subset the core consumes
//! natively: `providers{name, baseUrl, api, apiKey, headers, authHeader,
//! oauth, compat, models[{id, name, api, baseUrl, reasoning, input,
//! inputLimits, cost{+,tiers}, promptCache, contextWindow, maxTokens,
//! samplingParams, samplingParamsByThinkingLevel, headers, compat}],
//! modelOverrides{...}}`. JSONC like upstream: BOM + `//` and `/* */`
//! comments + trailing commas, string literals untouched. Unknown fields
//! are ignored (forward compat).
//!
//! E5S7 wire-API breadth: a models.json provider streams through ANY wire
//! API the core has a driver for ([`SUPPORTED_APIS`]) — not only
//! `openai-completions`. The effective api is the model-level `api` over
//! the provider-level one (upstream `modelFromJson`).
//!
//! Missing file = no-op; malformed file = typed `ModelsJsonError` — the run
//! continues with the bundled catalog (the caller logs the error, E3S1).
//!
//! Core ownership: a `(provider, model)` is core-native when
//! [`ModelsJson::owner`] returns the provider definition — the model is
//! listed in the provider's `models`, its effective api has a core driver,
//! and the documented v0 limit holds (E2S1): for a core-builtin provider
//! name, the bundled catalog entry wins per model id — except the
//! multi-API gateways (E5S6 slice b), where the models.json entry defines
//! the wire (user baseUrl + apiKey) and keeps precedence over a colliding
//! bundled id (upstream parity; the E5S6 bug round 1 regression guard).
//!
//! `modelOverrides` is the topmost user-config layer (upstream
//! `applyModelOverride`): it applies over the EFFECTIVE registry (bundled
//! catalog + models.json models + plugin models) — object fields merge
//! field by field, other fields replace, unknown ids are ignored
//! ([`ModelsJson::apply_model_overrides`], consumed by `Core::registry`).
//!
//! Credential: the provider's `apiKey` (literal or `$ENV_VAR` /
//! `${ENV_VAR}` interpolation, upstream `resolveConfigValue` template
//! semantics minus shell `!command`, which is a typed rejection — D12)
//! resolves first; without it, the existing core credential store applies
//! (auth.json → env, [`crate::auth::resolve_api_key`]). Provider- and
//! model-level `headers` resolve like `apiKey` (same `!command`
//! rejection); `authHeader: true` sends the resolved key as
//! `Authorization: Bearer <key>` (upstream `withConfiguredAuth`).
//!
//! `oauth` (upstream: only `"radius"`, requires `baseUrl`): parsed +
//! validated at load; the core has no radius login flow (MCP-oauth is
//! E3S6, radius is not ported) — a typed rejection at driver build.

use crate::provider::{OpenAiDriver, ProviderDriver};
use crate::registry::{Cost, InputLimits, Model, ModelRegistry, PromptCache};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::Arc;

/// E5S7: the wire APIs a models.json provider may use — every family the
/// core has a driver for (upstream models-configuration.md families:
/// openai-completions, openai-responses, anthropic-messages,
/// google-generative-ai, bedrock-converse-stream, mistral-conversations,
/// typesafe-system-one). The azure-openai-responses / openai-codex-responses
/// variants are typed rejections (azure needs deployment routing, codex a
/// ChatGPT account — neither has a models.json seam yet).
pub const SUPPORTED_APIS: [&str; 7] = [
    "openai-completions",
    "openai-responses",
    "anthropic-messages",
    "google-generative-ai",
    "bedrock-converse-stream",
    "mistral-conversations",
    "typesafe-system-one",
];

/// True when the core has a driver for `api` (E5S7 dispatch table).
pub fn is_supported_api(api: &str) -> bool {
    SUPPORTED_APIS.contains(&api)
}

/// One `<agent-dir>/models.json` provider (upstream `ModelsJsonProvider`;
/// unknown fields ignored).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Provider {
    /// Provider id (the `providers` map key; the registry provider name).
    pub id: String,
    /// E5S7: the provider `name` (upstream display name).
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api: Option<String>,
    pub api_key: Option<String>,
    /// E5S7: provider-level request headers (values resolve like `apiKey`;
    /// `!command` is a typed rejection — D12).
    pub headers: Option<BTreeMap<String, String>>,
    /// E5S7: send the resolved API key as `Authorization: Bearer`
    /// (upstream `authHeader`, default false).
    pub auth_header: Option<bool>,
    /// E5S7: the `oauth` login flow — upstream only `"radius"` (validated
    /// at load; the core cannot authenticate it — typed rejection at build).
    pub oauth: Option<String>,
    /// E5S13: the provider-level `compat` overrides (models-configuration.md
    /// §Compatibility) — overlaid per field over the catalog defaults, under
    /// the model-level `compat`.
    pub compat: Option<crate::provider::compat::Compat>,
    /// E5S13: the provider-level `promptCache` lifetimes (upstream
    /// models-configuration.md provider field).
    pub prompt_cache: Option<crate::registry::PromptCache>,
    /// E5S13: the provider-level `samplingParams` (merged into every request
    /// body of the provider's models — OpenAI-compatible APIs only).
    pub sampling_params: Option<serde_json::Value>,
    /// E5S7: the `modelOverrides` layer (upstream `ModelOverrideSchema` map:
    /// model id → override; applies over the effective registry).
    pub model_overrides: Option<BTreeMap<String, ModelOverride>>,
    /// Core-registry-shaped models: `api`/`provider` pre-filled (model-level
    /// `api`/`baseUrl` win over the provider's), upstream defaults applied
    /// (reasoning `false`, input `["text"]`, cost 0, contextWindow 128000,
    /// maxTokens 16384).
    pub models: Vec<Model>,
}

/// E5S7: one `modelOverrides` entry (upstream `ModelOverrideSchema` —
/// `ModelDefinitionSchema` minus `id`, all fields optional). Object fields
/// merge with the model's value field by field; other fields replace
/// (upstream `applyModelOverride`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOverride {
    pub name: Option<String>,
    pub reasoning: Option<bool>,
    pub thinking_level_map: Option<serde_json::Value>,
    pub input: Option<Vec<String>>,
    pub input_limits: Option<InputLimits>,
    pub cost: Option<PartialCost>,
    pub prompt_cache: Option<PromptCache>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    pub sampling_params: Option<serde_json::Value>,
    pub sampling_params_by_thinking_level: Option<serde_json::Value>,
    pub headers: Option<BTreeMap<String, String>>,
    pub compat: Option<crate::provider::compat::Compat>,
}

/// E5S7: the override-shaped cost (every field optional; `tiers` replaces
/// wholesale when present — upstream `applyModelOverride`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialCost {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub tiers: Option<Vec<crate::registry::CostTier>>,
}

/// The loaded file (missing file = empty).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelsJson {
    providers: BTreeMap<String, Provider>,
}

/// Typed models.json load error (E3S1: the run continues with the bundled
/// catalog; the message names the path).
#[derive(Debug)]
pub enum ModelsJsonError {
    /// The file could not be read (IO error; ENOENT is a no-op, not an error).
    Read(std::io::Error),
    /// Valid JSONC strip, invalid JSON (message includes the serde detail).
    Parse(String),
    /// Valid JSON, wrong shape (message includes the offending path).
    Schema(String),
}

impl fmt::Display for ModelsJsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(e) => write!(f, "models.json: {e}"),
            Self::Parse(e) => write!(f, "models.json: {e}"),
            Self::Schema(e) => write!(f, "models.json: {e}"),
        }
    }
}

impl std::error::Error for ModelsJsonError {}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ProviderRaw {
    name: Option<String>,
    base_url: Option<String>,
    api: Option<String>,
    api_key: Option<String>,
    /// E5S7: provider-level request headers (values resolve like `apiKey`).
    headers: Option<BTreeMap<String, String>>,
    /// E5S7: `Authorization: Bearer <key>` from the resolved key.
    auth_header: Option<bool>,
    /// E5S7: upstream only `"radius"` (validated at load).
    oauth: Option<String>,
    /// E5S13: upstream compat surface (typed subset honored; unknown fields
    /// inside `compat` are ignored — forward compat).
    compat: Option<crate::provider::compat::Compat>,
    prompt_cache: Option<crate::registry::PromptCache>,
    sampling_params: Option<serde_json::Value>,
    /// E5S7: the modelOverrides layer (model id → override).
    model_overrides: Option<BTreeMap<String, ModelOverride>>,
    models: Option<Vec<ModelRaw>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ModelRaw {
    id: String,
    name: Option<String>,
    /// E5S7: overrides the provider api.
    api: Option<String>,
    /// E5S7: overrides the provider baseUrl.
    base_url: Option<String>,
    reasoning: Option<bool>,
    input: Option<Vec<String>>,
    /// E5S7: upstream `inputLimits` (request-size + image caps).
    input_limits: Option<InputLimits>,
    cost: Option<Cost>,
    context_window: Option<u64>,
    max_tokens: Option<u64>,
    /// E5S2: the model's `thinkingLevelMap` (level → wire value | null).
    thinking_level_map: Option<serde_json::Value>,
    /// E5S13: the model-level `compat` overrides (win over the provider
    /// level per field).
    compat: Option<crate::provider::compat::Compat>,
    prompt_cache: Option<crate::registry::PromptCache>,
    sampling_params: Option<serde_json::Value>,
    /// E5S7: per-level sampling params merged over `samplingParams`.
    sampling_params_by_thinking_level: Option<serde_json::Value>,
    /// E5S7: model-level request headers (win over the provider's).
    headers: Option<BTreeMap<String, String>>,
}

/// Loads `<agent_dir>/models.json`. Missing file → `Ok` empty (no-op).
/// Malformed file → typed `Err` (the caller logs and continues).
pub fn load(agent_dir: &Path) -> std::result::Result<ModelsJson, ModelsJsonError> {
    let path = agent_dir.join("models.json");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ModelsJson::default()),
        Err(e) => return Err(ModelsJsonError::Read(e)),
    };
    let stripped = strip_jsonc(&raw);
    let parsed: serde_json::Value = serde_json::from_str(&stripped)
        .map_err(|e| ModelsJsonError::Parse(format!("{}: invalid JSON ({e})", path.display())))?;
    let Some(root) = parsed.as_object() else {
        return Err(ModelsJsonError::Schema(format!(
            "{}: top level must be an object",
            path.display()
        )));
    };
    let Some(providers) = root.get("providers") else {
        return Ok(ModelsJson::default()); // valid file, no providers
    };
    let Some(entries) = providers.as_object() else {
        return Err(ModelsJsonError::Schema(format!(
            "{}: `providers` must be an object",
            path.display()
        )));
    };
    let mut out = BTreeMap::new();
    for (id, entry) in entries {
        if !entry.is_object() {
            return Err(ModelsJsonError::Schema(format!(
                "{path}: provider `{id}` must be an object",
                path = path.display()
            )));
        }
        let raw: ProviderRaw = serde_json::from_value(entry.clone()).map_err(|e| {
            ModelsJsonError::Schema(format!(
                "{path}: provider `{id}`: {e}",
                path = path.display()
            ))
        })?;
        // E5S7 upstream validations (provider-composer.ts `applyModelsJson`
        // + model-config.ts schema): `oauth` is only "radius" and requires
        // a baseUrl; a provider must carry at least one of the fields that
        // make it meaningful.
        if let Some(o) = raw.oauth.as_deref() {
            if o != "radius" {
                return Err(ModelsJsonError::Schema(format!(
                    "{path}: provider `{id}`: `oauth` supports only \"radius\" (got {o:?})",
                    path = path.display()
                )));
            }
            if !raw
                .base_url
                .as_deref()
                .is_some_and(|b| !b.trim().is_empty())
            {
                return Err(ModelsJsonError::Schema(format!(
                    "{path}: provider `{id}`: \"baseUrl\" is required when \"oauth\" is set.",
                    path = path.display()
                )));
            }
        }
        let has_content = raw.models.as_ref().is_some_and(|m| !m.is_empty())
            || raw.base_url.is_some()
            || raw.headers.is_some()
            || raw.compat.is_some()
            || raw.model_overrides.as_ref().is_some_and(|o| !o.is_empty())
            || raw.api_key.is_some()
            || raw.oauth.is_some()
            || raw.auth_header.is_some();
        if !has_content {
            return Err(ModelsJsonError::Schema(format!(
                "{path}: provider `{id}`: must specify \"baseUrl\", \"headers\", \"compat\", \"modelOverrides\", or \"models\".",
                path = path.display()
            )));
        }
        let api = raw.api.clone();
        let mut models = Vec::new();
        for m in raw.models.unwrap_or_default() {
            // Upstream `modelFromJson`: an api at provider OR model level is
            // required; contextWindow/maxTokens must be positive.
            if m.api.is_none() && api.is_none() {
                return Err(ModelsJsonError::Schema(format!(
                    "{path}: provider `{id}`, model `{}`: no \"api\" specified. Set at provider or model level.",
                    m.id,
                    path = path.display()
                )));
            }
            for (field, v) in [
                ("contextWindow", m.context_window),
                ("maxTokens", m.max_tokens),
            ] {
                if v == Some(0) {
                    return Err(ModelsJsonError::Schema(format!(
                        "{path}: provider `{id}`, model `{}`: invalid {field}",
                        m.id,
                        path = path.display()
                    )));
                }
            }
            if let Some(input) = &m.input {
                for modality in input {
                    if modality != "text" && modality != "image" {
                        return Err(ModelsJsonError::Schema(format!(
                            "{path}: provider `{id}`, model `{}`: invalid input modality {modality:?} (expected \"text\" or \"image\")",
                            m.id,
                            path = path.display()
                        )));
                    }
                }
            }
            models.push(Model {
                id: m.id.clone(),
                name: m.name.unwrap_or_else(|| m.id.clone()),
                // E5S7: the model-level `api`/`baseUrl` win over the
                // provider's (upstream `modelFromJson`).
                api: m.api.clone().or_else(|| api.clone()).unwrap_or_default(),
                provider: id.clone(),
                base_url: m.base_url.clone().or_else(|| raw.base_url.clone()),
                reasoning: m.reasoning.unwrap_or(false),
                input: m.input.unwrap_or_else(|| vec!["text".to_string()]),
                input_limits: m.input_limits.clone(),
                cost: m.cost.unwrap_or_default(),
                // Upstream `model-config` defaults: a model without the
                // fields still gets them (compaction settings rely on a
                // Some contextWindow).
                context_window: m.context_window.or(Some(128_000)),
                // models.json extras are chat models (ModelRaw has no type).
                model_type: Some("chat".to_string()),
                // models.json extras carry no output modalities (E5S11:
                // only the catalog's image models do).
                output: Vec::new(),
                max_tokens: m.max_tokens.or(Some(16_384)),
                thinking_level_map: m.thinking_level_map.clone(),
                // E5S13: model-level over provider-level per field.
                compat: Some(crate::provider::compat::Compat::merge(
                    raw.compat.as_ref(),
                    m.compat.as_ref(),
                )),
                prompt_cache: m.prompt_cache.clone().or_else(|| raw.prompt_cache.clone()),
                sampling_params: m
                    .sampling_params
                    .clone()
                    .or_else(|| raw.sampling_params.clone()),
                sampling_params_by_thinking_level: m.sampling_params_by_thinking_level.clone(),
                headers: m.headers.clone(),
            });
        }
        out.insert(
            id.clone(),
            Provider {
                id: id.clone(),
                name: raw.name,
                base_url: raw.base_url,
                api,
                api_key: raw.api_key,
                headers: raw.headers,
                auth_header: raw.auth_header,
                oauth: raw.oauth,
                compat: raw.compat,
                prompt_cache: raw.prompt_cache,
                sampling_params: raw.sampling_params,
                model_overrides: raw.model_overrides,
                models,
            },
        );
    }
    Ok(ModelsJson { providers: out })
}

/// BOM + `//` line comments + `/* */` block comments + trailing commas,
/// string literals untouched (upstream `stripJsonComments` semantics plus
/// block comments, which the E3S1 acceptance names). Two passes: comments
/// first (string-aware), then trailing commas on the comment-free text
/// (upstream order — a comment may sit between the comma and the brace).
pub fn strip_jsonc(input: &str) -> String {
    strip_trailing_commas(&strip_comments(
        input.strip_prefix('\u{feff}').unwrap_or(input),
    ))
}

/// Drops `//` and `/* */` comments, string literals untouched.
fn strip_comments(input: &str) -> String {
    let c: Vec<char> = input.chars().collect();
    let n = c.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        match c[i] {
            '"' => copy_string(&c, &mut i, &mut out),
            '/' if i + 1 < n && c[i + 1] == '/' => {
                while i < n && c[i] != '\n' {
                    i += 1;
                }
            }
            '/' if i + 1 < n && c[i + 1] == '*' => {
                i += 2;
                while i + 1 < n && !(c[i] == '*' && c[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(n);
            }
            ch => {
                out.push(ch);
                i += 1;
            }
        }
    }
    out
}

/// Copies the string literal whose opening quote is at `c[*i]` verbatim
/// into `out` and advances `*i` past the closing quote (string interiors
/// are never inspected — shared by both JSONC passes).
fn copy_string(c: &[char], i: &mut usize, out: &mut String) {
    let n = c.len();
    out.push('"');
    *i += 1;
    while *i < n {
        if c[*i] == '\\' && *i + 1 < n {
            out.push(c[*i]);
            out.push(c[*i + 1]);
            *i += 2;
            continue;
        }
        out.push(c[*i]);
        *i += 1;
        if c[*i - 1] == '"' {
            break;
        }
    }
}

/// Trailing commas (upstream tolerance): a `,` whose only following
/// non-whitespace char is `}` or `]`, string literals untouched.
fn strip_trailing_commas(input: &str) -> String {
    let c: Vec<char> = input.chars().collect();
    let n = c.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        match c[i] {
            '"' => copy_string(&c, &mut i, &mut out),
            ',' => {
                let mut k = i + 1;
                while k < n && c[k].is_whitespace() {
                    k += 1;
                }
                i += 1;
                if !(k < n && (c[k] == '}' || c[k] == ']')) {
                    out.push(',');
                }
            }
            ch => {
                out.push(ch);
                i += 1;
            }
        }
    }
    out
}

impl ModelsJson {
    /// Read by the in-crate tests.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Read by the in-crate tests.
    #[allow(dead_code)]
    pub fn providers(&self) -> &BTreeMap<String, Provider> {
        &self.providers
    }

    pub fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.get(name)
    }

    /// The registry entry of a listed models.json model (any api).
    pub fn model(&self, provider: &str, id: &str) -> Option<&Model> {
        self.provider(provider)?.models.iter().find(|m| m.id == id)
    }

    /// The core-native owner of `(provider, model)`: the models.json
    /// provider definition when the core must serve the model itself —
    /// `Some` when the model is listed, its EFFECTIVE api (model-level over
    /// provider-level, E5S7) has a core driver ([`SUPPORTED_APIS`]), and
    /// (documented v0 limit, E2S1) the model id is not a bundled-catalog
    /// entry of a core-builtin provider — except the multi-API gateways,
    /// where the models.json entry defines the wire (user baseUrl + apiKey)
    /// and keeps precedence over a colliding bundled id (E5S6 bug round 1).
    pub fn owner(&self, provider: &str, model: &str) -> Option<&Provider> {
        let prov = self.provider(provider)?;
        let entry = prov.models.iter().find(|m| m.id == model)?;
        if !is_supported_api(&entry.api) {
            return None; // the effective api has no core driver (typed rejection at the CLI seam)
        }
        if crate::provider::is_builtin_provider(provider)
            && !crate::provider::is_gateway_provider(provider)
            && ModelRegistry::bundled().resolve(provider, model).is_some()
        {
            // Bundled catalog wins for that id (E2S1 limit). The gateways
            // are excluded: a models.json entry defines the wire (user
            // baseUrl + apiKey) and keeps precedence (E5S6 bug round 1).
            return None;
        }
        Some(prov)
    }

    /// The registry entries of every core-native model (picker/listing).
    pub fn core_models(&self) -> Vec<Model> {
        self.providers
            .values()
            .flat_map(|p| p.models.iter())
            .filter(|m| self.owner(&m.provider, &m.id).is_some())
            .cloned()
            .collect()
    }

    /// True when any provider carries a non-empty `modelOverrides` map —
    /// the effective registry must be built + overridden even when no
    /// models.json model is core-native (upstream: a modelOverrides-only
    /// provider is valid).
    pub fn has_model_overrides(&self) -> bool {
        self.providers
            .values()
            .any(|p| p.model_overrides.as_ref().is_some_and(|o| !o.is_empty()))
    }

    /// E5S7: apply the `modelOverrides` layer over the effective registry
    /// (upstream `applyModelOverride` — the topmost user-config layer,
    /// applied after the custom-model upserts): object fields merge field
    /// by field (`cost`, `inputLimits`, `promptCache`, `samplingParams`,
    /// `samplingParamsByThinkingLevel`, `thinkingLevelMap`, `compat`),
    /// other fields replace; unknown ids are ignored.
    pub fn apply_model_overrides(&self, registry: &mut ModelRegistry) {
        for (prov_id, prov) in &self.providers {
            let Some(overrides) = prov.model_overrides.as_ref() else {
                continue;
            };
            for (model_id, ov) in overrides {
                let key = format!("{prov_id}/{model_id}");
                if let Some(m) = registry.get_model_mut(&key) {
                    apply_model_override(m, ov);
                }
            }
        }
    }

    /// E5S7: the effective registry — the bundled catalog + the core-native
    /// models.json models + the provider-plugin models, with the merge
    /// rules `Core::registry` documents:
    /// - an extra never replaces a bundled entry (`merged_with`'s
    ///   `or_insert` — the E2S1 limit), EXCEPT
    /// - **gateway-provider ids** (E5S7 bug round 1, LOW 7): the models.json
    ///   entry owns the wire (`owner()` gives it precedence over a colliding
    ///   bundled id — E5S6), so it REPLACES the bundled entry here too
    ///   (upstream `applyModelsJson`: `models[existingIndex] = model`).
    ///   Without it, `inputLimits`/`cost.tiers`/`contextWindow` on a
    ///   colliding gateway id (e.g. `opencode/beam-free`) silently resolved
    ///   from the BUNDLED entry while the wire ran the models.json entry —
    ///   contradicting the precedence the docs claim. The replacement
    ///   applies to the models.json entries only (collected before the
    ///   plugin models join the extras).
    /// - the `modelOverrides` layer applies on top (upstream order:
    ///   `applyModelsJson` upserts first, `applyModelOverride` after).
    pub fn effective_registry(&self, plugin_models: &[crate::registry::Model]) -> ModelRegistry {
        let mut extra = self.core_models();
        // E5S7 bug round 2 (LOW): dedupe by provider/id keeping the FIRST
        // occurrence. The wire side (`owner()`, `ModelsJson::model()`,
        // `build_driver`'s entry lookup) all use `find` — first wins. A
        // gateway provider whose `models` array lists a duplicate id would
        // otherwise reach the `set_model` loop twice (array order: last
        // wins in the registry) — re-creating exactly the wire/registry
        // misalignment LOW 7 eliminated (no load-time duplicate validation
        // exists; the trigger is a misconfig).
        let mut seen = BTreeSet::new();
        let gateway_entries: Vec<crate::registry::Model> = extra
            .iter()
            .filter(|m| crate::provider::is_gateway_provider(&m.provider))
            .filter(|m| seen.insert(format!("{}/{}", m.provider, m.id)))
            .cloned()
            .collect();
        extra.extend_from_slice(plugin_models);
        let mut merged = ModelRegistry::bundled().merged_with(&extra);
        for m in gateway_entries {
            merged.set_model(m);
        }
        self.apply_model_overrides(&mut merged);
        merged
    }
}

/// Upstream `applyModelOverride` (provider-composer.ts): the per-field
/// merge of one override over one registry model.
fn apply_model_override(m: &mut Model, ov: &ModelOverride) {
    if let Some(name) = &ov.name {
        m.name = name.clone();
    }
    if let Some(reasoning) = ov.reasoning {
        m.reasoning = reasoning;
    }
    // thinkingLevelMap: shallow key merge (upstream {...model, ...override}).
    if let Some(map) = ov.thinking_level_map.as_ref() {
        let dst = m
            .thinking_level_map
            .get_or_insert_with(|| serde_json::Value::Object(Default::default()));
        if let (Some(src), Some(dst)) = (map.as_object(), dst.as_object_mut()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(input) = &ov.input {
        m.input = input.clone();
    }
    m.input_limits = merge_input_limits(m.input_limits.as_ref(), ov.input_limits.as_ref());
    if let Some(c) = &ov.cost {
        if let Some(v) = c.input {
            m.cost.input = v;
        }
        if let Some(v) = c.output {
            m.cost.output = v;
        }
        if let Some(v) = c.cache_read {
            m.cost.cache_read = v;
        }
        if let Some(v) = c.cache_write {
            m.cost.cache_write = v;
        }
        if let Some(t) = &c.tiers {
            m.cost.tiers = t.clone();
        }
    }
    m.prompt_cache = merge_prompt_cache(m.prompt_cache.as_ref(), ov.prompt_cache.as_ref());
    if let Some(w) = ov.context_window {
        m.context_window = Some(w);
    }
    if let Some(t) = ov.max_tokens {
        m.max_tokens = Some(t);
    }
    // samplingParams: shallow object merge (upstream {...model, ...override}).
    if let Some(sp) = ov.sampling_params.as_ref() {
        m.sampling_params = Some(merge_objects(m.sampling_params.as_ref(), Some(sp)));
    }
    // samplingParamsByThinkingLevel: PER-LEVEL merge — upstream
    // `mergeSamplingParamsByThinkingLevel` does
    // `merged[level] = {...base?.[level], ...params}` (the plain
    // `merge_objects` replaced the whole level entry, dropping the
    // base's keys inside it — E5S7 bug round 1 LOW 5b).
    if let Some(sbl) = ov.sampling_params_by_thinking_level.as_ref() {
        m.sampling_params_by_thinking_level = Some(merge_sampling_params_by_level(
            m.sampling_params_by_thinking_level.as_ref(),
            sbl,
        ));
    }
    m.compat = Some(crate::provider::compat::Compat::merge(
        m.compat.as_ref(),
        ov.compat.as_ref(),
    ));
}

/// Upstream `mergeInputLimits`: per-field merge, `images` nested,
/// `images.resize` nested.
fn merge_input_limits(
    base: Option<&InputLimits>,
    over: Option<&InputLimits>,
) -> Option<InputLimits> {
    let Some(over) = over else {
        return base.cloned();
    };
    let mut out = base.cloned().unwrap_or_default();
    if over.max_request_bytes.is_some() {
        out.max_request_bytes = over.max_request_bytes;
    }
    if let Some(img) = &over.images {
        let cur = out.images.get_or_insert_with(Default::default);
        if let Some(r) = &img.resize {
            let rc = cur.resize.get_or_insert_with(Default::default);
            if r.max_width.is_some() {
                rc.max_width = r.max_width;
            }
            if r.max_height.is_some() {
                rc.max_height = r.max_height;
            }
            if r.max_bytes.is_some() {
                rc.max_bytes = r.max_bytes;
            }
            if r.jpeg_quality.is_some() {
                rc.jpeg_quality = r.jpeg_quality;
            }
        }
        if img.max_per_message.is_some() {
            cur.max_per_message = img.max_per_message;
        }
        if img.max_per_request.is_some() {
            cur.max_per_request = img.max_per_request;
        }
    }
    Some(out)
}

/// Upstream `promptCache` merge: per-tier (`short`/`long`) override.
fn merge_prompt_cache(
    base: Option<&PromptCache>,
    over: Option<&PromptCache>,
) -> Option<PromptCache> {
    let Some(over) = over else {
        return base.cloned();
    };
    let mut out = base.cloned().unwrap_or_default();
    if over.short.is_some() {
        out.short = over.short;
    }
    if over.long.is_some() {
        out.long = over.long;
    }
    Some(out)
}

/// Shallow object merge: the override's keys win; non-object values pass
/// through (the override replaces the base).
fn merge_objects(
    base: Option<&serde_json::Value>,
    over: Option<&serde_json::Value>,
) -> serde_json::Value {
    let (Some(base), Some(over)) = (base, over) else {
        return over
            .cloned()
            .unwrap_or_else(|| base.cloned().unwrap_or_default());
    };
    match (base.as_object(), over.as_object()) {
        (Some(b), Some(o)) => {
            let mut out = b.clone();
            for (k, v) in o {
                out.insert(k.clone(), v.clone());
            }
            serde_json::Value::Object(out)
        }
        _ => over.clone(),
    }
}

/// E5S7 bug round 1 (LOW 5b): upstream `mergeSamplingParamsByThinkingLevel`
/// (provider-composer.ts) — per level: the override's level params merge
/// over the base's SAME-LEVEL params (`merged[level] = {...base?.[level],
/// ...params}`). Upstream iterates the fixed level list — an unknown level
/// key in the override is dropped (parity); every base level survives.
/// A NON-object override value for a level contributes nothing (the JS
/// spread of a non-object is empty — E5S7 bug round 2 LOW): the base's
/// same-level params survive, and a level with no base stays absent
/// (wire-equivalent to upstream's `{}` — no params either way).
fn merge_sampling_params_by_level(
    base: Option<&serde_json::Value>,
    over: &serde_json::Value,
) -> serde_json::Value {
    const LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    let Some(om) = over.as_object() else {
        // The override is not an object — it replaces the base wholesale
        // (upstream's spread semantics for a non-object).
        return over.clone();
    };
    let mut out = match base {
        Some(b) if b.is_object() => b.clone(),
        _ => serde_json::json!({}),
    };
    let Some(outm) = out.as_object_mut() else {
        return over.clone();
    };
    for level in LEVELS {
        // E5S7 bug round 2 (LOW): only OBJECT values merge. The
        // `merge_objects` replace arm (`_ => over.clone()`) used to
        // REPLACE the level with a non-object override value
        // (`{"low": null}` wiped a base `{"low": {...}}`), while
        // upstream's spread of a non-object contributes nothing —
        // the base survives.
        if let Some(params) = om.get(*level).filter(|v| v.is_object()) {
            let merged_level = match outm.get(*level) {
                Some(b) => merge_objects(Some(b), Some(params)),
                _ => params.clone(),
            };
            outm.insert((*level).to_string(), merged_level);
        }
    }
    out
}

/// E5S7: enforce the model's `inputLimits` (models-configuration.md
/// §Input limits) at the request seam — the single choke point every
/// driver call passes through (`Core`'s `model_call`). Typed errors, never
/// a crash. The `images.resize` profile is parsed data only (enforcement
/// needs an image codec; no std-first dependency exists yet — flagged).
/// `maxRequestBytes` measures the serialized conversation payload (the
/// dominant term of the provider request body — the driver adds the
/// envelope around it).
pub fn enforce_input_limits(limits: &InputLimits, convo: &[serde_json::Value]) -> Result<()> {
    if let Some(max) = limits.max_request_bytes {
        let size = serde_json::to_vec(convo)
            .context("serializing the conversation for the request-size check")?
            .len() as u64;
        if size > max {
            bail!(
                "request exceeds the model's inputLimits.maxRequestBytes ({max} bytes; the conversation serializes to {size} bytes)"
            );
        }
    }
    if let Some(img) = &limits.images {
        let mut total: u64 = 0;
        for m in convo {
            let mut per_msg: u64 = 0;
            if let Some(blocks) = m.get("content").and_then(serde_json::Value::as_array) {
                for b in blocks {
                    let t = b
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    if t == "image" || t == "image_url" {
                        per_msg += 1;
                    }
                }
            }
            if let Some(max) = img.max_per_message {
                if per_msg > max {
                    bail!(
                        "a message exceeds the model's inputLimits.images.maxPerMessage ({max} images)"
                    );
                }
            }
            total += per_msg;
        }
        if let Some(max) = img.max_per_request {
            if total > max {
                bail!(
                    "request exceeds the model's inputLimits.images.maxPerRequest ({max} images)"
                );
            }
        }
    }
    Ok(())
}

/// Builds the core driver for a core-owned models.json model (E3S1; E5S7:
/// every supported wire API, not only openai-completions): the driver for
/// the model's EFFECTIVE api on the provider's (or the model's) `baseUrl` +
/// the resolved `apiKey` (the `--api-key` run override wins, E5S12), with
/// the resolved headers (`headers` chain + `authHeader`), the E5S13 wire
/// state + compat surface, and the entry's thinking/sampling metadata.
/// Typed errors (no crash): unsupported api, missing `baseUrl`, `!command`
/// keys/headers, unresolvable `$ENV_VAR` references, no credential, the
/// `oauth` (radius) flow, bedrock env credentials.
pub fn build_driver(
    prov: &Provider,
    model_id: &str,
    agent_dir: &Path,
    api_key_override: Option<&str>,
    wire: &crate::provider::WirePolicy,
) -> Result<ProviderDriver> {
    let entry = prov.models.iter().find(|m| m.id == model_id);
    // E5S7: the effective api — the model-level `api` wins over the
    // provider's (upstream `modelFromJson`).
    let api = entry
        .map(|m| m.api.as_str())
        .filter(|a| !a.is_empty())
        .or(prov.api.as_deref())
        .with_context(|| {
            format!(
                "models.json provider `{}`: no `api` (set it at provider or model level)",
                prov.id
            )
        })?;
    if !is_supported_api(api) {
        bail!(
            "models.json provider `{}` uses api {api:?}, which has no core driver yet (supported wire APIs: {})",
            prov.id,
            SUPPORTED_APIS.join(", ")
        );
    }
    // E5S7: the `oauth` flow — the core has no radius login (MCP-oauth is
    // E3S6; radius is not ported): typed rejection, never a silent no-auth.
    if let Some(o) = &prov.oauth {
        bail!(
            "models.json provider `{}` uses oauth {o:?} — the core cannot run that login flow (typed rejection)",
            prov.id
        );
    }
    let base = entry
        .and_then(|m| m.base_url.as_deref())
        .filter(|b| !b.trim().is_empty())
        .or(prov.base_url.as_deref().filter(|b| !b.trim().is_empty()))
        .with_context(|| format!("models.json provider `{}`: `baseUrl` is required", prov.id))?
        .to_string();
    let key = match api_key_override {
        Some(k) => k.to_string(),
        None => resolve_key(prov, agent_dir)?,
    };
    // E5S7: the header chain (upstream `resolveCompatibilityRequestConfig`
    // + `rawModelHeaders` ordering, low → high): the model's own headers,
    // the provider headers, the modelOverrides headers, the definition
    // headers on top; values resolve like `apiKey` (`!command` is a typed
    // rejection — D12); `authHeader: true` adds `Authorization: Bearer`.
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    merge_header_layer(
        &mut headers,
        entry.and_then(|m| m.headers.as_ref()),
        prov,
        "model",
    )?;
    merge_header_layer(&mut headers, prov.headers.as_ref(), prov, "provider")?;
    merge_header_layer(
        &mut headers,
        prov.model_overrides
            .as_ref()
            .and_then(|o| o.get(model_id))
            .and_then(|o| o.headers.as_ref()),
        prov,
        "modelOverrides",
    )?;
    merge_header_layer(
        &mut headers,
        entry.and_then(|m| m.headers.as_ref()),
        prov,
        "model",
    )?;
    if prov.auth_header.unwrap_or(false) {
        headers.insert("Authorization".to_string(), format!("Bearer {key}"));
    }
    // E5S13: the wire state from the merged settings (resolved once at
    // startup — `wire_policy`) + the resolved compat surface
    // (catalog base — none for a custom provider — under the models.json
    // provider/model `compat`) + the entry's sampling metadata.
    let (retry, cache_active) = wire.clone();
    let cache_long = std::env::var("PI_CACHE_RETENTION")
        .map(|v| v == "long")
        .unwrap_or(false);
    let compat = crate::provider::compat::resolve(&prov.id, model_id, agent_dir);
    // E5S7 bug round 2 (scope): the `modelOverrides` layer rides the wire
    // too. `apply_model_override` merges `reasoning`/`thinkingLevelMap`/
    // `maxTokens`/`samplingParams`/`samplingParamsByThinkingLevel` into the
    // effective registry, but this builder read them from the RAW entry —
    // an override for them was silently ignored on the wire (the same
    // class as MED 3's compat fix). The entry IS the registry's source for
    // this model, so re-applying this provider's override for the id here
    // mirrors the registry merge exactly (same function, same order); only
    // the five thinking/sampling fields are consumed from the result (the
    // other merged fields — name/cost/inputLimits/... — are registry-
    // surface, and `compat` layers via `compat::resolve` above — MED 3).
    // An unlisted model (entry None — unreachable behind `owner()` on the
    // production paths) keeps the registry's "unknown ids are ignored"
    // rule: no override applied.
    let mut eff = entry.cloned().unwrap_or_default();
    if entry.is_some() {
        if let Some(ov) = prov.model_overrides.as_ref().and_then(|o| o.get(model_id)) {
            apply_model_override(&mut eff, ov);
        }
    }
    // E5S13 fix: the models.json entry's thinking metadata rides the
    // driver too (a models.json model with `reasoning: true` +
    // `thinkingLevelMap` streams its thinking level — the entry was
    // previously dropped, a silent no-op).
    let meta = crate::provider::ThinkingMeta {
        reasoning: eff.reasoning,
        level_map: eff.thinking_level_map.clone(),
        max_tokens: eff.max_tokens,
    };
    let sampling_params = eff.sampling_params.clone();
    let sampling_by_level = eff.sampling_params_by_thinking_level.clone();
    let model = model_id.to_string();
    Ok(match api {
        "openai-completions" => ProviderDriver::OpenAi(Arc::new(
            OpenAiDriver::new(base, key, model)
                .with_thinking(meta, None)
                .with_retry(retry)
                .with_compat(compat)
                .with_cache(cache_active, cache_long)
                .with_sampling_params(sampling_params)
                .with_sampling_params_by_thinking_level(sampling_by_level)
                .with_headers(headers),
        )),
        "openai-responses" => ProviderDriver::Responses(Arc::new(
            crate::provider::responses::ResponsesDriver::new(base, key, model)
                .with_thinking(meta, None)
                .with_retry(retry)
                .with_compat(compat)
                .with_cache(cache_active, cache_long)
                .with_headers(headers),
        )),
        "anthropic-messages" => ProviderDriver::Anthropic(Arc::new(
            crate::provider::anthropic::AnthropicDriver::new(base, key, model)
                .with_thinking(meta, None)
                .with_retry(retry)
                .with_compat(compat)
                .with_cache(cache_active, cache_long)
                .with_headers(headers),
        )),
        "google-generative-ai" => ProviderDriver::Google(Arc::new(
            crate::provider::google::GoogleDriver::new(base, key, model)
                .with_thinking(meta, None)
                .with_retry(retry)
                .with_headers(headers),
        )),
        "mistral-conversations" => ProviderDriver::Mistral(Arc::new(
            crate::provider::mistral::MistralDriver::new(base, key, model)
                .with_thinking(meta, None)
                .with_retry(retry)
                .with_compat(compat)
                .with_headers(headers),
        )),
        "typesafe-system-one" => ProviderDriver::SystemOne(Arc::new(
            crate::provider::system_one::SystemOneDriver::new(base, key, model)
                .with_retry(retry)
                .with_headers(headers),
        )),
        // E5S7: bedrock-converse-stream — the env-credential seam of
        // `build_provider_keyed` (amazon-bedrock); the provider's `baseUrl`
        // overrides the region-derived endpoint (the mock/e2e seam).
        // `authHeader` is a typed rejection: the Authorization header is
        // SigV4-owned on this wire.
        "bedrock-converse-stream" => {
            if prov.auth_header.unwrap_or(false) {
                bail!(
                    "models.json provider `{}` sets `authHeader` on the bedrock-converse-stream wire — the Authorization header is SigV4-owned (typed rejection)",
                    prov.id
                );
            }
            // E5S7 bug round 1 (MED 2): the header chain is checked too —
            // a literal `Authorization` entry (any case, any layer) would
            // ride ALONGSIDE the SigV4 `authorization` entry (reqwest
            // `.header()` appends → TWO Authorization headers on the wire,
            // a cryptic AWS rejection). The header is SigV4-owned on this
            // wire — typed rejection, mirroring the `authHeader` arm above
            // (the bedrock.rs field doc's "never an Authorization entry"
            // invariant is enforced here, not just claimed).
            if crate::provider::has_explicit_authorization(&headers) {
                bail!(
                    "models.json provider `{}` sets an explicit Authorization header on the bedrock-converse-stream wire — the Authorization header is SigV4-owned (typed rejection)",
                    prov.id
                );
            }
            let access = std::env::var("AWS_ACCESS_KEY_ID").with_context(|| {
                format!(
                    "models.json provider `{}` uses api bedrock-converse-stream — AWS_ACCESS_KEY_ID is required (env credentials)",
                    prov.id
                )
            })?;
            let secret = std::env::var("AWS_SECRET_ACCESS_KEY").with_context(|| {
                format!(
                    "models.json provider `{}` uses api bedrock-converse-stream — AWS_SECRET_ACCESS_KEY is required (env credentials)",
                    prov.id
                )
            })?;
            let token = std::env::var("AWS_SESSION_TOKEN")
                .ok()
                .filter(|t| !t.is_empty());
            let region = std::env::var("AWS_REGION")
                .ok()
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| "us-east-1".to_string());
            ProviderDriver::Bedrock(Arc::new(
                crate::provider::bedrock::BedrockDriver::new(region, access, secret, token, model)
                    .with_thinking(meta, None)
                    .with_retry(retry)
                    .with_base_url(base)
                    .with_headers(headers),
            ))
        }
        _ => unreachable!("the api is validated against SUPPORTED_APIS above"),
    })
}

/// One header layer into the chain (later layers win per key; values
/// resolve like `apiKey` — a `!command` value is a typed rejection, D12).
fn merge_header_layer(
    headers: &mut BTreeMap<String, String>,
    layer: Option<&BTreeMap<String, String>>,
    prov: &Provider,
    what: &str,
) -> Result<()> {
    let Some(layer) = layer else {
        return Ok(());
    };
    for (name, value) in layer {
        if value.starts_with('!') {
            bail!(
                "models.json provider `{}` uses a `!command` {what} header value — shell commands are not supported (use a literal value or $ENV_VAR)",
                prov.id
            );
        }
        let resolved = resolve_template(value).with_context(|| {
            format!("models.json provider `{}` {what} header `{name}`", prov.id)
        })?;
        headers.insert(name.clone(), resolved);
    }
    Ok(())
}

/// Provider `apiKey` (literal or env template) first; without it, the
/// existing core credential store (auth.json → env).
fn resolve_key(prov: &Provider, agent_dir: &Path) -> Result<String> {
    match &prov.api_key {
        Some(t) if t.starts_with('!') => bail!(
            "models.json provider `{}` uses a `!command` apiKey — shell commands are not supported (use a literal key or $ENV_VAR)",
            prov.id
        ),
        Some(t) => resolve_template(t)
            .with_context(|| format!("models.json provider `{}` apiKey", prov.id)),
        None => crate::auth::resolve_api_key(&prov.id, agent_dir),
    }
}

/// Upstream `resolveConfigValue` template subset (`$NAME`, `${NAME}`,
/// `$$`/`$!` escapes; mixed literals). A referenced env var that is unset is
/// a typed error naming it (upstream `resolveConfigValueOrThrow`).
pub fn resolve_template(value: &str) -> Result<String> {
    let mut out = String::with_capacity(value.len());
    let c: Vec<char> = value.chars().collect();
    let n = c.len();
    let mut i = 0;
    while i < n {
        if c[i] != '$' {
            out.push(c[i]);
            i += 1;
            continue;
        }
        let next = c.get(i + 1);
        match next {
            Some('$') => {
                out.push('$');
                i += 2;
            }
            // E5S7 bug round 1 (MED 1): `$!` is an escape like `$$` — the
            // `$` is the escape introducer and the literal is `!`
            // (upstream `parseConfigValueTemplate`: `nextChar === "$" ||
            // nextChar === "!"` → append `nextChar`, skip 2).
            Some('!') => {
                out.push('!');
                i += 2;
            }
            Some('{') => {
                let end = c[i + 2..]
                    .iter()
                    .position(|&ch| ch == '}')
                    .map(|p| i + 2 + p);
                match end {
                    Some(end)
                        if c[i + 2..end]
                            .iter()
                            .all(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                            && !c[i + 2..end].is_empty() =>
                    {
                        let name: String = c[i + 2..end].iter().collect();
                        match std::env::var(&name) {
                            Ok(v) if !v.is_empty() => out.push_str(&v),
                            // E5S7 bug round 1 (LOW 6): upstream
                            // `resolveEnvConfigValue` (`env?.[name] ||
                            // process.env[name] || undefined`) — an EMPTY
                            // value is falsy → unset → the typed resolve
                            // error (an empty CI var must not ride an empty
                            // `Bearer `/header onto the wire).
                            _ => {
                                bail!("env var {name} is not set (an empty value counts as unset)")
                            }
                        }
                        i = end + 1;
                    }
                    _ => {
                        // Not a valid ${NAME}: keep verbatim (upstream).
                        out.push('$');
                        i += 1;
                    }
                }
            }
            Some(first) if first.is_ascii_alphabetic() || *first == '_' => {
                let mut end = i + 1;
                while end < n && (c[end].is_ascii_alphanumeric() || c[end] == '_') {
                    end += 1;
                }
                let name: String = c[i + 1..end].iter().collect();
                match std::env::var(&name) {
                    Ok(v) if !v.is_empty() => out.push_str(&v),
                    // E5S7 bug round 1 (LOW 6): empty = unset (upstream
                    // `resolveEnvConfigValue`) — typed error, never an
                    // empty value on the wire.
                    _ => bail!("env var {name} is not set (an empty value counts as unset)"),
                }
                i = end;
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// E5S13 bug round 1: the default wire state for the build tests (the
    /// temp agent dirs carry no settings.json).
    fn wire() -> crate::provider::WirePolicy {
        (crate::provider::RetryPolicy::default(), true)
    }

    fn tmpdir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-mj-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// E5S7 fix round 3 (LOW, test-only): `std::env` is process-global and
    /// `cargo test` runs the tests in parallel threads — the three bedrock
    /// tests share `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY` (the e2e
    /// test SETS them, the rejection tests require them ABSENT), so their
    /// set_var/remove_var/build_driver regions race in both directions (the
    /// e2e `set_var` landing in a rejection test's remove→build gap →
    /// `unwrap_err()` panics; a rejection test's `remove_var` landing
    /// between the e2e test's `set_var` and its build → the e2e build fails
    /// on absent credentials). This mutex serializes those regions; each
    /// test holds its guard to the end of its body, so the remove-at-start
    /// hermeticism still covers a panic that leaked the vars.
    static AWS_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Lock [`AWS_ENV_LOCK`], recovering from a poisoned lock: the guarded
    /// resource is the env-var state, not the lock — a sibling test that
    /// panicked while holding it must not cascade a "poisoned lock" panic
    /// into the other bedrock tests.
    fn lock_aws_env() -> std::sync::MutexGuard<'static, ()> {
        AWS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    const SOLHEIM: &str = r#"{
  // solheim case (JSONC, BOM-free here)
  "providers": {
    "solheim": {
      "name": "Solheim",
      "baseUrl": "https://api.solheim.ai/v1",
      "api": "openai-completions",
      "apiKey": "$SOLHEIM_API_KEY",
      "models": [
        { "id": "qwen3.8-27b", "name": "Qwen3.8 27B", "reasoning": false,
          "input": ["text"], "cost": {"input": 0, "output": 0},
          "contextWindow": 262144, "maxTokens": 65534 }
      ]
    }
  }
}
"#;

    #[test]
    fn strip_jsonc_handles_bom_comments_and_trailing_commas() {
        let raw = "\u{feff}{\n/* block\ncomment */\n\"k\": \"v // not a comment, ] /* keep\", /* tail */\n\"k2\": [1, 2,], // line\n}\n";
        let out = strip_jsonc(raw);
        assert_eq!(
            out, "{\n\n\"k\": \"v // not a comment, ] /* keep\", \n\"k2\": [1, 2] \n}\n",
            "string contents stay, comments + trailing commas go"
        );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["k"], "v // not a comment, ] /* keep");
        assert_eq!(v["k2"], serde_json::json!([1, 2]));
    }

    #[test]
    fn missing_file_is_noop() {
        let d = tmpdir();
        let mj = load(&d).unwrap();
        assert!(mj.is_empty());
    }

    #[test]
    fn malformed_file_is_typed_error() {
        let d = tmpdir();
        std::fs::write(d.join("models.json"), "{nope").unwrap();
        assert!(matches!(load(&d), Err(ModelsJsonError::Parse(_))));
        std::fs::write(d.join("models.json"), r#"{"providers": []}"#).unwrap();
        assert!(matches!(load(&d), Err(ModelsJsonError::Schema(_))));
        std::fs::write(d.join("models.json"), r#"{"providers": {"p": "x"}}"#).unwrap();
        let e = load(&d).unwrap_err().to_string();
        assert!(e.contains("`p`"), "{e}");
    }

    #[test]
    fn parses_solheim_shape_with_defaults() {
        let d = tmpdir();
        std::fs::write(d.join("models.json"), SOLHEIM).unwrap();
        let mj = load(&d).unwrap();
        let p = mj.provider("solheim").expect("solheim provider");
        assert_eq!(p.base_url.as_deref(), Some("https://api.solheim.ai/v1"));
        assert_eq!(p.api.as_deref(), Some("openai-completions"));
        assert_eq!(p.api_key.as_deref(), Some("$SOLHEIM_API_KEY"));
        assert_eq!(p.name.as_deref(), Some("Solheim"));
        let m = &p.models[0];
        assert_eq!(m.id, "qwen3.8-27b");
        assert_eq!(m.name, "Qwen3.8 27B");
        assert_eq!(m.provider, "solheim");
        assert_eq!(m.api, "openai-completions");
        assert_eq!(m.context_window, Some(262144));
        assert_eq!(m.max_tokens, Some(65534));
        assert_eq!(m.input, vec!["text"]);
        assert!(!m.reasoning);
        // Defaults applied (upstream): absent cost fields are 0.
        assert_eq!(m.cost.cache_read, 0.0);
    }

    #[test]
    fn missing_window_and_tokens_get_upstream_defaults() {
        // Upstream `model-config` defaults (contextWindow 128000, maxTokens
        // 16384): a model WITHOUT the fields must still get them, else
        // `compaction_settings` (src/agent.rs) returns None and
        // auto-compaction is silently off.
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{"providers": {"p": {"api": "openai-completions", "models": [{"id": "m1"}]}}}"#,
        )
        .unwrap();
        let mj = load(&d).unwrap();
        let m = mj.model("p", "m1").expect("model m1");
        assert_eq!(m.context_window, Some(128_000));
        assert_eq!(m.max_tokens, Some(16_384));
    }

    #[test]
    fn model_without_id_is_schema_error() {
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{"providers": {"p": {"models": [{"name": "no id"}]}}}"#,
        )
        .unwrap();
        let e = load(&d).unwrap_err().to_string();
        assert!(e.contains("id"), "{e}");
    }

    /// E5S7: the upstream load-time validations (provider-composer.ts
    /// `applyModelsJson` + `modelFromJson`): oauth is only "radius" and
    /// requires baseUrl; a provider must carry a meaningful field; a model
    /// needs an api at provider or model level; contextWindow/maxTokens
    /// must be positive; input modalities are text|image.
    #[test]
    fn e5s7_load_validations() {
        let load_err = |json: &str| {
            let d = tmpdir();
            std::fs::write(d.join("models.json"), json).unwrap();
            load(&d).unwrap_err().to_string()
        };
        let e = load_err(r#"{"providers": {"p": {"oauth": "github", "baseUrl": "http://x"}}}"#);
        assert!(e.contains("radius"), "{e}");
        let e = load_err(r#"{"providers": {"p": {"oauth": "radius"}}}"#);
        assert!(e.contains("baseUrl"), "{e}");
        let e = load_err(r#"{"providers": {"p": {"name": "P"}}}"#);
        assert!(e.contains("must specify"), "{e}");
        let e = load_err(r#"{"providers": {"p": {"models": [{"id": "m"}]}}}"#);
        assert!(e.contains("no \"api\" specified"), "{e}");
        let e = load_err(
            r#"{"providers": {"p": {"api": "openai-completions", "models": [{"id": "m", "contextWindow": 0}]}}}"#,
        );
        assert!(e.contains("invalid contextWindow"), "{e}");
        let e = load_err(
            r#"{"providers": {"p": {"api": "openai-completions", "models": [{"id": "m", "maxTokens": 0}]}}}"#,
        );
        assert!(e.contains("invalid maxTokens"), "{e}");
        let e = load_err(
            r#"{"providers": {"p": {"api": "openai-completions", "models": [{"id": "m", "input": ["video"]}]}}}"#,
        );
        assert!(e.contains("input modality"), "{e}");
        // A modelOverrides-only provider is valid (upstream).
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{"providers": {"p": {"modelOverrides": {"m1": {"contextWindow": 999}}}}}"#,
        )
        .unwrap();
        assert!(load(&d).is_ok());
        assert!(
            load_err(r#"{"providers": {"p": {"modelOverrides": {}}}}"#).contains("must specify")
        );
    }

    /// E5S7: the full field surface parses — provider name/headers/
    /// authHeader/modelOverrides + model api/baseUrl/headers/inputLimits/
    /// cost.tiers/samplingParamsByThinkingLevel; the model-level api and
    /// baseUrl win over the provider's.
    #[test]
    fn e5s7_full_field_surface_parses() {
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{
  "providers": {
    "p": {
      "name": "P",
      "baseUrl": "https://provider.example/v1",
      "api": "openai-completions",
      "apiKey": "literal-key",
      "headers": {"X-Provider": "$E5S7_HDR_PROVIDER"},
      "authHeader": true,
      "modelOverrides": {
        "bundled-one": {"contextWindow": 555, "cost": {"input": 1.5}}
      },
      "models": [
        {
          "id": "m1",
          "api": "anthropic-messages",
          "baseUrl": "https://model.example",
          "reasoning": true,
          "input": ["text", "image"],
          "inputLimits": {
            "maxRequestBytes": 1048576,
            "images": {"maxPerMessage": 2, "maxPerRequest": 5,
              "resize": {"maxWidth": 1000, "maxHeight": 1000, "maxBytes": 500000, "jpegQuality": 70}}
          },
          "cost": {"input": 2, "output": 8, "cacheRead": 0.2, "cacheWrite": 2.5,
            "tiers": [{"inputTokensAbove": 100000, "input": 4, "output": 16, "cacheRead": 0.4, "cacheWrite": 5}]},
          "promptCache": {"short": 300, "long": 3600},
          "contextWindow": 200000,
          "maxTokens": 32000,
          "samplingParams": {"temperature": 0.5},
          "samplingParamsByThinkingLevel": {"high": {"temperature": 0.9}},
          "headers": {"X-Model": "m1"},
          "thinkingLevelMap": {"high": "high"},
          "compat": {"thinkingFormat": "zai"}
        }
      ]
    }
  }
}"#,
        )
        .unwrap();
        std::env::set_var("E5S7_HDR_PROVIDER", "prov-value");
        let mj = load(&d).unwrap();
        let p = mj.provider("p").unwrap();
        assert_eq!(p.name.as_deref(), Some("P"));
        assert_eq!(p.auth_header, Some(true));
        assert_eq!(
            p.headers
                .as_ref()
                .unwrap()
                .get("X-Provider")
                .map(String::as_str),
            Some("$E5S7_HDR_PROVIDER")
        );
        let ov = p
            .model_overrides
            .as_ref()
            .unwrap()
            .get("bundled-one")
            .unwrap();
        assert_eq!(ov.context_window, Some(555));
        assert_eq!(ov.cost.as_ref().unwrap().input, Some(1.5));
        let m = mj.model("p", "m1").unwrap();
        // Model-level api/baseUrl win over the provider's.
        assert_eq!(m.api, "anthropic-messages");
        assert_eq!(m.base_url.as_deref(), Some("https://model.example"));
        let limits = m.input_limits.as_ref().unwrap();
        assert_eq!(limits.max_request_bytes, Some(1_048_576));
        let img = limits.images.as_ref().unwrap();
        assert_eq!(img.max_per_message, Some(2));
        assert_eq!(img.max_per_request, Some(5));
        let resize = img.resize.as_ref().unwrap();
        assert_eq!(resize.max_width, Some(1000));
        assert_eq!(resize.jpeg_quality, Some(70));
        assert_eq!(m.cost.tiers.len(), 1);
        assert_eq!(m.cost.tiers[0].input_tokens_above, 100_000);
        assert_eq!(m.cost.tiers[0].input, 4.0);
        assert_eq!(m.prompt_cache.clone().unwrap().long, Some(3600));
        assert_eq!(
            m.sampling_params_by_thinking_level.clone().unwrap()["high"]["temperature"],
            serde_json::json!(0.9)
        );
        assert_eq!(m.headers.clone().unwrap()["X-Model"], "m1");
        std::env::remove_var("E5S7_HDR_PROVIDER");
    }

    /// E5S7: `cost.tiers` selection (upstream `calculateCost`): the highest
    /// matching `inputTokensAbove` (strictly below the request-wide input =
    /// input + cacheRead + cacheWrite) prices the FULL request.
    #[test]
    fn e5s7_cost_tiers_select_rates() {
        let cost: Cost = serde_json::from_value(serde_json::json!({
            "input": 1, "output": 5, "cacheRead": 0.1, "cacheWrite": 1.25,
            "tiers": [
                {"inputTokensAbove": 50000, "input": 2, "output": 8, "cacheRead": 0.2, "cacheWrite": 2.5},
                {"inputTokensAbove": 100000, "input": 4, "output": 16, "cacheRead": 0.4, "cacheWrite": 5}
            ]
        }))
        .unwrap();
        // Below every threshold: the base rates.
        let base = cost.rates_for(49_999);
        assert_eq!((base.input, base.output), (1.0, 5.0));
        // Above 50k, below 100k: the first tier.
        let t1 = cost.rates_for(60_000);
        assert_eq!((t1.input, t1.output), (2.0, 8.0));
        // The request-wide input counts cache tokens too: 60k input +
        // 45k cache = 105k > 100k → the second tier.
        let t2 = cost.rates_for(60_000 + 45_000);
        assert_eq!((t2.input, t2.cache_write), (4.0, 5.0));
        // Strictly-above: exactly at a threshold stays on the lower tier.
        let edge = cost.rates_for(100_000);
        assert_eq!(edge.input, 2.0);
        // The usage seam prices with the tier rates (model.rs cost_usd).
        let usage = crate::model::Usage {
            input: 60_000,
            output: 1_000,
            cache_read: 45_000,
            cache_write: 0,
        };
        // 105k input → tier 2: (105k... input priced at 4/M, output 16/M.
        let expected = 60_000.0 / 1e6 * 4.0 + 1_000.0 / 1e6 * 16.0 + 45_000.0 / 1e6 * 0.4;
        assert!((usage.cost_usd(Some(&cost)) - expected).abs() < 1e-12);
        // No tiers: the base rates (the catalog default path).
        let plain = Cost::default();
        assert_eq!(plain.rates_for(1_000_000), plain);
    }

    /// E5S7: `modelOverrides` apply over the effective registry (upstream
    /// `applyModelOverride`): cost merges field by field, scalars replace,
    /// unknown ids are ignored, nested objects merge.
    #[test]
    fn e5s7_model_overrides_apply() {
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{
  "providers": {
    "anthropic": {
      "modelOverrides": {
        "claude-fable-5": {
          "name": "Fable (overridden)",
          "contextWindow": 500000,
          "cost": {"input": 11},
          "inputLimits": {"images": {"maxPerRequest": 7, "resize": {"maxWidth": 800}}},
          "promptCache": {"short": 60}
        },
        "does-not-exist": {"contextWindow": 1}
      }
    }
  }
}"#,
        )
        .unwrap();
        let mj = load(&d).unwrap();
        assert!(mj.has_model_overrides());
        let mut registry = ModelRegistry::bundled().merged_with(&[]);
        mj.apply_model_overrides(&mut registry);
        // The catalog model got the override.
        let m = registry.resolve("anthropic", "claude-fable-5").unwrap();
        assert_eq!(m.name, "Fable (overridden)");
        assert_eq!(m.context_window, Some(500_000));
        // cost merges field by field (input 11, the catalog output/cache kept).
        assert_eq!(m.cost.input, 11.0);
        assert_eq!(m.cost.output, 50.0);
        // inputLimits merge nested; the catalog's other fields survive.
        let img = m.input_limits.as_ref().unwrap().images.as_ref().unwrap();
        assert_eq!(img.max_per_request, Some(7));
        assert_eq!(img.resize.as_ref().unwrap().max_width, Some(800));
        assert_eq!(img.resize.as_ref().unwrap().max_height, Some(2000));
        assert_eq!(
            m.input_limits.as_ref().unwrap().max_request_bytes,
            Some(33_554_432)
        );
        // promptCache merges per tier.
        let pc = m.prompt_cache.as_ref().unwrap();
        assert_eq!(pc.short, Some(60));
        assert_eq!(pc.long, Some(3600));
        // The unknown id is ignored (no panic, no entry).
        assert!(registry.resolve("anthropic", "does-not-exist").is_none());
        // A model WITHOUT an override is untouched.
        let untouched = registry.resolve("anthropic", "claude-haiku-4-5").unwrap();
        assert_eq!(untouched.cost.input, 1.0);
    }

    /// E5S7 bug round 1 (LOW 5b) regression: the override's
    /// `samplingParamsByThinkingLevel` merges PER LEVEL (upstream
    /// `mergeSamplingParamsByThinkingLevel`: `merged[level] =
    // {...base?.[level], ...params}`) — the base's keys inside a level
    /// survive; upstream iterates the fixed level list (an unknown level
    /// key in the override is dropped — parity).
    #[test]
    fn e5s7_model_overrides_sampling_by_level_merge_per_level() {
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{
  "providers": {
    "lvl2": {
      "baseUrl": "http://x",
      "api": "openai-completions",
      "models": [{
        "id": "m1",
        "samplingParamsByThinkingLevel": {
          "low": {"temperature": 0.1, "top_p": 0.8},
          "off": {"temperature": 0.2}
        }
      }],
      "modelOverrides": {
        "m1": {
          "samplingParamsByThinkingLevel": {
            "low": {"top_p": 0.5},
            "high": {"temperature": 0.9},
            "weird": {"temperature": 1.0}
          }
        }
      }
    }
  }
}"#,
        )
        .unwrap();
        let mj = load(&d).unwrap();
        let mut registry = ModelRegistry::bundled().merged_with(&mj.core_models());
        mj.apply_model_overrides(&mut registry);
        let m = registry.resolve("lvl2", "m1").unwrap();
        let sbl = m.sampling_params_by_thinking_level.as_ref().unwrap();
        // The shared level merges per key: the base's `temperature` survives,
        // the override's `top_p` wins.
        assert_eq!(sbl["low"]["temperature"], serde_json::json!(0.1));
        assert_eq!(sbl["low"]["top_p"], serde_json::json!(0.5));
        // A base-only level survives untouched.
        assert_eq!(sbl["off"]["temperature"], serde_json::json!(0.2));
        // An override-only level is added.
        assert_eq!(sbl["high"]["temperature"], serde_json::json!(0.9));
        // Unknown level keys are dropped (upstream's fixed level list).
        assert!(sbl.get("weird").is_none());
    }

    /// E5S7 bug round 2 (LOW) regression: a NON-object value for a level in
    /// the override's `samplingParamsByThinkingLevel` contributes nothing
    /// (upstream spreads it — `merged[level] = {...base?.[level], ...null}`
    /// — a non-object spread is empty): the base's same-level params
    /// SURVIVE. Before the fix `merge_objects`' replace arm wiped them
    /// (`{"low": null}` over `{"low": {...}}` → no params for that level;
    /// upstream would send the base's). A non-object level with no base
    /// stays absent (wire-equivalent to upstream's `{}` — no params either
    /// way); object levels still merge/insert as before.
    #[test]
    fn e5s7_model_overrides_sampling_by_level_non_object_keeps_base() {
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{
  "providers": {
    "lvl3": {
      "baseUrl": "http://x",
      "api": "openai-completions",
      "models": [{
        "id": "m1",
        "samplingParamsByThinkingLevel": {
          "low": {"temperature": 0.1, "top_p": 0.8},
          "off": {"temperature": 0.2}
        }
      }],
      "modelOverrides": {
        "m1": {
          "samplingParamsByThinkingLevel": {
            "low": null,
            "high": 5,
            "medium": "x",
            "max": {"temperature": 0.7}
          }
        }
      }
    }
  }
}"#,
        )
        .unwrap();
        let mj = load(&d).unwrap();
        let mut registry = ModelRegistry::bundled().merged_with(&mj.core_models());
        mj.apply_model_overrides(&mut registry);
        let m = registry.resolve("lvl3", "m1").unwrap();
        let sbl = m.sampling_params_by_thinking_level.as_ref().unwrap();
        // The null-overridden level KEEPS the base's params.
        assert_eq!(sbl["low"]["temperature"], serde_json::json!(0.1));
        assert_eq!(sbl["low"]["top_p"], serde_json::json!(0.8));
        // A base level the override does not touch survives.
        assert_eq!(sbl["off"]["temperature"], serde_json::json!(0.2));
        // Non-object levels with no base stay absent (upstream: `{}`).
        assert!(sbl.get("high").is_none(), "{sbl}");
        assert!(sbl.get("medium").is_none(), "{sbl}");
        // Object levels still merge/insert as before.
        assert_eq!(sbl["max"]["temperature"], serde_json::json!(0.7));
    }

    /// E5S7 bug round 1 (LOW 7) regression: a gateway-provider id colliding
    /// with the bundled catalog — the models.json entry REPLACES the
    /// bundled entry in the effective registry (matching `owner()`, which
    /// gives the wire to the models.json entry — E5S6). Before the fix the
    /// wire ran the models.json entry while cost/contextWindow/inputLimits
    /// silently resolved from the BUNDLED one. Upstream `applyModelsJson`
    /// replaces the colliding entry (`models[existingIndex] = model`); the
    /// `modelOverrides` layer applies on top of the replacement (upstream
    /// order).
    #[test]
    fn e5s7_gateway_collision_entry_replaces_bundled_in_effective_registry() {
        // The collision is real (owner_rules pins it): the bundled catalog
        // carries opencode/beam-free.
        assert!(ModelRegistry::bundled()
            .resolve("opencode", "beam-free")
            .is_some());
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{
  "providers": {
    "opencode": {
      "baseUrl": "http://gw",
      "api": "openai-completions",
      "models": [{
        "id": "beam-free",
        "contextWindow": 12345,
        "cost": {"input": 7},
        "inputLimits": {"maxRequestBytes": 999}
      }],
      "modelOverrides": {
        "beam-free": {"contextWindow": 54321}
      }
    }
  }
}"#,
        )
        .unwrap();
        let mj = load(&d).unwrap();
        // The wire owner is the models.json entry (E5S6 — unchanged).
        assert!(mj.owner("opencode", "beam-free").is_some());
        let reg = mj.effective_registry(&[]);
        let m = reg.resolve("opencode", "beam-free").unwrap();
        // The models.json entry's metadata now applies (LOW 7) — the
        // override's contextWindow won over the entry's (merge order).
        assert_eq!(m.context_window, Some(54321));
        assert_eq!(m.cost.input, 7.0);
        assert_eq!(
            m.input_limits.as_ref().and_then(|l| l.max_request_bytes),
            Some(999)
        );
        // A non-colliding id on the gateway name is unaffected.
        assert!(reg.resolve("opencode", "no-such-id").is_none());
        // A NON-gateway builtin collision keeps the bundled entry (E2S1 —
        // the owner() rule: not core-native, so not in the merge at all).
        let d2 = tmpdir();
        std::fs::write(
            d2.join("models.json"),
            r#"{
  "providers": {
    "openai": {
      "baseUrl": "http://proxy",
      "api": "openai-completions",
      "models": [{"id": "gpt-4o", "contextWindow": 1}]
    }
  }
}"#,
        )
        .unwrap();
        let mj2 = load(&d2).unwrap();
        assert!(mj2.owner("openai", "gpt-4o").is_none());
        let reg2 = mj2.effective_registry(&[]);
        let m2 = reg2.resolve("openai", "gpt-4o").unwrap();
        assert_ne!(m2.context_window, Some(1), "bundled entry kept (E2S1)");
    }

    /// E5S7 bug round 2 (LOW) regression: a gateway provider whose `models`
    /// array lists the SAME id twice — the effective registry must resolve
    /// the FIRST occurrence, matching the wire (`owner()`/`model()`/
    /// `build_driver` all use `find` — first wins). Before the fix the
    /// `set_model` loop applied both entries in array order (last won in
    /// the registry) while the wire ran the first — the wire/registry
    /// misalignment LOW 7 eliminated, re-created for duplicate ids. No
    /// load-time duplicate validation exists (the trigger is a misconfig).
    #[test]
    fn e5s7_gateway_duplicate_id_resolves_to_first_occurrence() {
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{
  "providers": {
    "opencode": {
      "baseUrl": "http://gw",
      "api": "openai-completions",
      "models": [
        {"id": "beam-free", "contextWindow": 111, "cost": {"input": 1}},
        {"id": "beam-free", "contextWindow": 222, "cost": {"input": 2}}
      ]
    }
  }
}"#,
        )
        .unwrap();
        let mj = load(&d).unwrap();
        // The input shape reaches the merge with BOTH entries ...
        assert_eq!(
            mj.core_models()
                .iter()
                .filter(|m| m.id == "beam-free")
                .count(),
            2
        );
        // ... and the wire side is the FIRST (find).
        let wire_entry = mj.model("opencode", "beam-free").unwrap();
        assert_eq!(wire_entry.context_window, Some(111));
        // The effective registry agrees with the wire (first wins).
        let reg = mj.effective_registry(&[]);
        let m = reg.resolve("opencode", "beam-free").unwrap();
        assert_eq!(m.context_window, Some(111));
        assert_eq!(m.cost.input, 1.0);
    }

    /// E5S7: `enforce_input_limits` — the request-size + image caps are
    /// typed errors; the catalog's own limits parse (frozen snapshot).
    #[test]
    fn e5s7_input_limits_enforced() {
        let limits: InputLimits = serde_json::from_value(serde_json::json!({
            "maxRequestBytes": 100,
            "images": {"maxPerMessage": 1, "maxPerRequest": 2}
        }))
        .unwrap();
        let small = vec![serde_json::json!({"role": "user", "content": "hi"})];
        enforce_input_limits(&limits, &small).unwrap();
        // maxRequestBytes: the serialized conversation over the cap.
        let big = vec![serde_json::json!({"role": "user", "content": "x".repeat(200)})];
        let e = enforce_input_limits(&limits, &big).unwrap_err().to_string();
        assert!(e.contains("maxRequestBytes"), "{e}");
        // Image caps (pi-format image blocks) — no request-size cap here
        // (the convos below serialize over the 100-byte cap above).
        let img_limits: InputLimits = serde_json::from_value(serde_json::json!({
            "images": {"maxPerMessage": 1, "maxPerRequest": 2}
        }))
        .unwrap();
        let img = |n: usize| {
            let blocks: Vec<serde_json::Value> = (0..n)
                .map(|i| serde_json::json!({"type": "image", "data": format!("d{i}")}))
                .collect();
            vec![serde_json::json!({"role": "user", "content": blocks})]
        };
        enforce_input_limits(&img_limits, &img(1)).unwrap();
        let e = enforce_input_limits(&img_limits, &img(2))
            .unwrap_err()
            .to_string();
        assert!(e.contains("maxPerMessage"), "{e}");
        let two_msgs: Vec<serde_json::Value> = vec![
            serde_json::json!({"role": "user", "content": [
                {"type": "image", "data": "a"}, {"type": "text", "text": "t"}]}),
            serde_json::json!({"role": "user", "content": [
                {"type": "image", "data": "b"}]}),
        ];
        enforce_input_limits(&img_limits, &two_msgs).unwrap(); // 1 + 1 = 2 ≤ maxPerRequest
        let three: Vec<serde_json::Value> = vec![
            serde_json::json!({"role": "user", "content": [
                {"type": "image", "data": "a"}]}),
            serde_json::json!({"role": "user", "content": [
                {"type": "image", "data": "b"}, {"type": "image", "data": "c"}]}),
        ];
        // The second message has 2 images (> maxPerMessage 1).
        let e = enforce_input_limits(&img_limits, &three)
            .unwrap_err()
            .to_string();
        assert!(e.contains("maxPerMessage"), "{e}");
        // The catalog carries inputLimits (frozen snapshot — the registry
        // parses them into the typed surface).
        let cat = ModelRegistry::bundled()
            .resolve("anthropic", "claude-fable-5")
            .unwrap();
        assert!(
            cat.input_limits.is_some(),
            "the catalog entry carries inputLimits"
        );
        // ...and cost.tiers parse where the catalog carries them.
        let haiku = ModelRegistry::bundled()
            .resolve("anthropic", "claude-haiku-5-5")
            .unwrap();
        assert!(
            !haiku.cost.tiers.is_empty(),
            "the catalog entry carries cost.tiers"
        );
    }

    #[test]
    fn owner_rules() {
        let d = tmpdir();
        std::fs::write(
            d.join("models.json"),
            r#"{
  "providers": {
    "newprov": { "baseUrl": "http://x", "api": "openai-completions",
      "models": [{ "id": "m1" }, { "id": "m2" }] },
    "anthro": { "baseUrl": "http://y", "api": "anthropic-messages",
      "models": [{ "id": "m1" }] },
    "weird": { "baseUrl": "http://z", "api": "some-future-api",
      "models": [{ "id": "m1" }] },
    "openai": { "baseUrl": "http://proxy", "api": "openai-completions",
      "models": [{ "id": "gpt-4o" }, { "id": "proxy-only" }] },
    "opencode": { "baseUrl": "http://gw", "api": "openai-completions",
      "models": [{ "id": "beam-free" }, { "id": "my-custom-id" }] }
  }
}"#,
        )
        .unwrap();
        let mj = load(&d).unwrap();
        // New provider, listed model, openai-completions → core-native.
        assert!(mj.owner("newprov", "m1").is_some());
        assert!(mj.owner("newprov", "m2").is_some());
        // Model not in the list.
        assert!(mj.owner("newprov", "nope").is_none());
        // Unknown provider.
        assert!(mj.owner("ghost", "m1").is_none());
        // E5S7: anthropic-messages is core-native (wire-API breadth).
        assert!(mj.owner("anthro", "m1").is_some());
        // An api without a core driver is not core-native (typed
        // rejection at the CLI seam).
        assert!(mj.owner("weird", "m1").is_none());
        // Bundled catalog wins for a builtin provider name + bundled id…
        assert!(mj.owner("openai", "gpt-4o").is_none());
        // …but a models.json-only id on a builtin name is core-native.
        assert!(mj.owner("openai", "proxy-only").is_some());
        // Multi-API gateway: the models.json entry keeps precedence even
        // for a bundled-catalog id (the entry defines the wire — the E5S6
        // bug-round-1 regression guard). The collision is real (a catalog
        // change would make the case vacuous):
        assert!(ModelRegistry::bundled()
            .resolve("opencode", "beam-free")
            .is_some());
        assert!(mj.owner("opencode", "beam-free").is_some());
        // …and a non-colliding id on a gateway name is core-native too.
        assert!(mj.owner("opencode", "my-custom-id").is_some());
        // core_models carries exactly the owned entries.
        let cm = mj.core_models();
        let keys: Vec<String> = cm
            .iter()
            .map(|m| format!("{}/{}", m.provider, m.id))
            .collect();
        assert_eq!(
            keys,
            vec![
                "anthro/m1",
                "newprov/m1",
                "newprov/m2",
                "openai/proxy-only",
                "opencode/beam-free",
                "opencode/my-custom-id"
            ]
        );
    }

    #[test]
    fn resolve_template_upstream_semantics() {
        std::env::set_var("E3S1_TMPL_A", "alpha");
        assert_eq!(resolve_template("literal").unwrap(), "literal");
        assert_eq!(resolve_template("$E3S1_TMPL_A").unwrap(), "alpha");
        assert_eq!(resolve_template("${E3S1_TMPL_A}").unwrap(), "alpha");
        assert_eq!(
            resolve_template("pre-$E3S1_TMPL_A-post").unwrap(),
            "pre-alpha-post"
        );
        // Upstream `resolveConfigValue`: `$b` is an env reference (a bare
        // `$` before a valid name) — an unset var is a typed error.
        let e = resolve_template("a$E3S1_TMPL_UNSET2")
            .unwrap_err()
            .to_string();
        assert!(e.contains("E3S1_TMPL_UNSET2"), "{e}");
        assert_eq!(resolve_template("$$").unwrap(), "$");
        // E5S7 bug round 1 (MED 1) regression: `$!` resolves to a literal
        // `!` (the `$` is consumed as the escape introducer — upstream
        // `parseConfigValueTemplate` treats `$` and `!` identically), not
        // to `$!`.
        assert_eq!(resolve_template("$!").unwrap(), "!");
        assert_eq!(resolve_template("pass$!word").unwrap(), "pass!word");
        assert_eq!(resolve_template("$!$!").unwrap(), "!!");
        assert_eq!(resolve_template("$!$E3S1_TMPL_A").unwrap(), "!alpha");
        std::env::remove_var("E3S1_TMPL_A");
        let e = resolve_template("$E3S1_TMPL_UNSET")
            .unwrap_err()
            .to_string();
        assert!(e.contains("E3S1_TMPL_UNSET"), "{e}");
        assert!(!e.contains("$E3S1_TMPL_UNSET"), "no material: {e}");
        // E5S7 bug round 1 (LOW 6) regression: an EMPTY env var counts as
        // unset (upstream `resolveEnvConfigValue`: `"" || ... || undefined`)
        // — a typed error, never an empty value on the wire.
        std::env::set_var("E3S1_TMPL_EMPTY", "");
        let e = resolve_template("$E3S1_TMPL_EMPTY")
            .unwrap_err()
            .to_string();
        assert!(e.contains("E3S1_TMPL_EMPTY"), "{e}");
        assert!(!e.contains("$E3S1_TMPL_EMPTY"), "no material: {e}");
        let e = resolve_template("pre-${E3S1_TMPL_EMPTY}-post")
            .unwrap_err()
            .to_string();
        assert!(e.contains("E3S1_TMPL_EMPTY"), "{e}");
        std::env::remove_var("E3S1_TMPL_EMPTY");
    }

    fn base_prov(api: &str) -> Provider {
        Provider {
            id: "p".into(),
            base_url: Some("http://x".into()),
            api: Some(api.into()),
            api_key: Some("k".into()),
            ..Default::default()
        }
    }

    #[test]
    fn build_driver_requires_base_and_key() {
        let d = tmpdir();
        let prov = Provider {
            base_url: None,
            ..base_prov("openai-completions")
        };
        let e = build_driver(&prov, "m", &d, None, &wire())
            .unwrap_err()
            .to_string();
        assert!(e.contains("baseUrl"), "{e}");
        let weird = base_prov("some-future-api");
        let e = build_driver(&weird, "m", &d, None, &wire())
            .unwrap_err()
            .to_string();
        assert!(e.contains("no core driver yet"), "{e}");
        let cmd = Provider {
            api_key: Some("!cmd-key".into()),
            ..base_prov("openai-completions")
        };
        let e = build_driver(&cmd, "m", &d, None, &wire())
            .unwrap_err()
            .to_string();
        assert!(e.contains("not supported"), "{e}");
        // E5S7: oauth (radius) — the core cannot authenticate: typed rejection.
        let oauth = Provider {
            oauth: Some("radius".into()),
            ..base_prov("openai-completions")
        };
        let e = build_driver(&oauth, "m", &d, None, &wire())
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot run that login flow"), "{e}");
        // No apiKey → the core credential store (auth.json) applies.
        std::fs::write(
            d.join("auth.json"),
            r#"{"p": {"type": "api_key", "key": "stored"}}"#,
        )
        .unwrap();
        let stored = Provider {
            api_key: None,
            ..base_prov("openai-completions")
        };
        assert!(matches!(
            build_driver(&stored, "m", &d, None, &wire()),
            Ok(ProviderDriver::OpenAi(_))
        ));
    }

    /// E5S7: the model-level `api` picks the wire family; an entry with a
    /// model-level api over a provider-level one streams through the
    /// MODEL's api (upstream `modelFromJson`).
    #[test]
    fn build_driver_dispatches_per_effective_api() {
        let d = tmpdir();
        let prov = Provider {
            id: "p".into(),
            base_url: Some("http://x".into()),
            api: Some("openai-completions".into()),
            api_key: Some("k".into()),
            models: vec![
                Model {
                    id: "anthro-model".into(),
                    api: "anthropic-messages".into(),
                    provider: "p".into(),
                    ..Default::default()
                },
                Model {
                    id: "plain".into(),
                    api: "openai-completions".into(),
                    provider: "p".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert!(matches!(
            build_driver(&prov, "anthro-model", &d, None, &wire()),
            Ok(ProviderDriver::Anthropic(_))
        ));
        assert!(matches!(
            build_driver(&prov, "plain", &d, None, &wire()),
            Ok(ProviderDriver::OpenAi(_))
        ));
    }

    /// E5S7: the header chain + authHeader on the wire — provider and model
    /// headers resolve like apiKey (env templates; `!command` typed), the
    /// model layer wins per key, authHeader sends the Bearer key; the
    /// driver's own auth yields to an explicit Authorization header.
    #[tokio::test]
    async fn e5s7_headers_and_auth_header_on_the_wire() {
        let d = tmpdir();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sse = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"hdr-ok\"}}]}\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\ndata: [DONE]\n";
        let base =
            crate::provider::mock::start_mock(crate::provider::mock::sse_response(sse), tx).await;
        std::env::set_var("E5S7_HDR_KEY", "env-key");
        std::env::set_var("E5S7_HDR_MODEL", "model-value");
        let prov = Provider {
            id: "hdr".into(),
            base_url: Some(base),
            api: Some("openai-completions".into()),
            api_key: Some("literal-key".into()),
            headers: Some(
                [("X-Provider".to_string(), "$E5S7_HDR_KEY".to_string())]
                    .into_iter()
                    .collect(),
            ),
            auth_header: Some(true),
            models: vec![Model {
                id: "m1".into(),
                api: "openai-completions".into(),
                provider: "hdr".into(),
                headers: Some(
                    [("X-Model".to_string(), "$E5S7_HDR_MODEL".to_string())]
                        .into_iter()
                        .collect(),
                ),
                ..Default::default()
            }],
            ..Default::default()
        };
        let drv = build_driver(&prov, "m1", &d, None, &wire()).unwrap();
        let turn = drv
            .complete(
                &[serde_json::json!({"role": "user", "content": "hi"})],
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .expect("stream through the mock");
        assert_eq!(turn.text.as_deref(), Some("hdr-ok"));
        let rec = rx.recv().await.expect("mock recorded the request");
        let lower = rec.to_lowercase();
        assert!(lower.contains("x-provider: env-key"), "{rec}");
        assert!(lower.contains("x-model: model-value"), "{rec}");
        // authHeader: the resolved key rides as Authorization: Bearer —
        // exactly once (the driver's default bearer yields to it).
        assert_eq!(
            lower.matches("authorization: bearer ").count(),
            1,
            "exactly one Authorization header: {rec}"
        );
        assert!(lower.contains("authorization: bearer literal-key"), "{rec}");
        std::env::remove_var("E5S7_HDR_KEY");
        std::env::remove_var("E5S7_HDR_MODEL");
    }

    /// E5S7: a `!command` header value is a typed rejection (D12 — never
    /// execute shell from models.json), like the apiKey case.
    #[test]
    fn e5s7_command_header_value_is_typed_rejection() {
        let d = tmpdir();
        let prov = Provider {
            id: "hdr".into(),
            base_url: Some("http://x".into()),
            api: Some("openai-completions".into()),
            api_key: Some("k".into()),
            headers: Some(
                [("X-Bad".to_string(), "!curl evil".to_string())]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        };
        let e = build_driver(&prov, "m", &d, None, &wire())
            .unwrap_err()
            .to_string();
        assert!(e.contains("shell commands are not supported"), "{e}");
        assert!(e.contains("provider header"), "{e}");
    }

    /// The core driver hits the provider baseUrl with the resolved key:
    /// $ENV_VAR interpolation, bearer auth, streaming response.
    #[tokio::test]
    async fn build_driver_streams_through_mock_with_env_key() {
        let d = tmpdir();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sse = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"mj-ok\"}}]}\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\ndata: [DONE]\n";
        let base =
            crate::provider::mock::start_mock(crate::provider::mock::sse_response(sse), tx).await;
        let prov = Provider {
            id: "mj".into(),
            base_url: Some(base),
            api: Some("openai-completions".into()),
            api_key: Some("$E3S1_MJ_KEY".into()),
            models: vec![],
            compat: None,
            prompt_cache: None,
            sampling_params: None,
            ..Default::default()
        };
        std::env::set_var("E3S1_MJ_KEY", "mj-env-key");
        let drv = build_driver(&prov, "m1", &d, None, &wire()).unwrap();
        let turn = drv
            .complete(
                &[serde_json::json!({"role": "user", "content": "hi"})],
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .expect("stream through the mock");
        assert_eq!(turn.text.as_deref(), Some("mj-ok"));
        std::env::remove_var("E3S1_MJ_KEY");
        let rec = rx.recv().await.expect("mock recorded the request");
        assert!(rec.contains("authorization: bearer mj-env-key"), "{rec}");
        assert!(rec.contains("/chat/completions"), "{rec}");
    }

    /// E5S7: `samplingParamsByThinkingLevel` — the active level's params
    /// merge over `samplingParams` on the wire (openai-completions).
    #[tokio::test]
    async fn e5s7_sampling_params_by_thinking_level_on_the_wire() {
        let d = tmpdir();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sse = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"lvl-ok\"}}]}\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\ndata: [DONE]\n";
        let base =
            crate::provider::mock::start_mock(crate::provider::mock::sse_response(sse), tx).await;
        let prov = Provider {
            id: "lvl".into(),
            base_url: Some(base),
            api: Some("openai-completions".into()),
            api_key: Some("k".into()),
            models: vec![Model {
                id: "m1".into(),
                api: "openai-completions".into(),
                provider: "lvl".into(),
                reasoning: true,
                thinking_level_map: Some(serde_json::json!({"high": "high"})),
                sampling_params: Some(serde_json::json!({"temperature": 0.5})),
                sampling_params_by_thinking_level: Some(serde_json::json!({
                    "high": {"temperature": 0.9}, "low": {"temperature": 0.1}
                })),
                ..Default::default()
            }],
            ..Default::default()
        };
        let drv = build_driver(&prov, "m1", &d, None, &wire()).unwrap();
        drv.set_thinking_level(Some("high"));
        drv.complete(
            &[serde_json::json!({"role": "user", "content": "hi"})],
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .expect("stream");
        let rec = rx.recv().await.unwrap();
        let body: serde_json::Value =
            serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        // The "high" level params won over the base samplingParams.
        assert_eq!(body["temperature"], serde_json::json!(0.9));
        assert_eq!(body["reasoning_effort"], serde_json::json!("high"));
    }

    /// E5S7 bug round 2 (scope) regression: the `modelOverrides`
    /// thinking/sampling fields ride the wire. `build_driver` used to read
    /// `reasoning`/`thinkingLevelMap`/`maxTokens`/`samplingParams`/
    /// `samplingParamsByThinkingLevel` from the raw models.json entry —
    /// an override for them was merged into the effective registry but
    /// silently ignored on the wire. The entry now rides the driver with
    /// the provider's override applied (the same `apply_model_override`
    /// the registry uses). Here the entry carries NO thinking/sampling
    /// data at all — everything asserted below comes from the override.
    /// (`maxTokens` rides the same path; the openai-completions wire does
    /// not surface it — the anthropic thinking budget consumes it.)
    #[tokio::test]
    async fn e5s7_model_overrides_thinking_and_sampling_on_the_wire() {
        let d = tmpdir();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sse = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"ovr-ok\"}}]}\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\ndata: [DONE]\n";
        let base =
            crate::provider::mock::start_mock(crate::provider::mock::sse_response(sse), tx).await;
        let prov = Provider {
            id: "ovr".into(),
            base_url: Some(base),
            api: Some("openai-completions".into()),
            api_key: Some("k".into()),
            models: vec![Model {
                id: "m1".into(),
                api: "openai-completions".into(),
                provider: "ovr".into(),
                ..Default::default()
            }],
            model_overrides: Some(
                [(
                    "m1".to_string(),
                    ModelOverride {
                        reasoning: Some(true),
                        thinking_level_map: Some(serde_json::json!({"high": "high"})),
                        sampling_params: Some(
                            serde_json::json!({"temperature": 0.5, "top_p": 0.8}),
                        ),
                        sampling_params_by_thinking_level: Some(
                            serde_json::json!({"high": {"temperature": 0.9}}),
                        ),
                        ..Default::default()
                    },
                )]
                .into(),
            ),
            ..Default::default()
        };
        let drv = build_driver(&prov, "m1", &d, None, &wire()).unwrap();
        drv.set_thinking_level(Some("high"));
        drv.complete(
            &[serde_json::json!({"role": "user", "content": "hi"})],
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .expect("stream");
        let rec = rx.recv().await.unwrap();
        let body: serde_json::Value =
            serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        // The override's reasoning + thinkingLevelMap ride (E5S13 surface).
        assert_eq!(
            body["reasoning_effort"],
            serde_json::json!("high"),
            "{body}"
        );
        // The override's by-level params ride at the active level, merged
        // per key over the override's samplingParams (top_p survives).
        assert_eq!(body["temperature"], serde_json::json!(0.9), "{body}");
        assert_eq!(body["top_p"], serde_json::json!(0.8), "{body}");
    }

    fn json_http_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// E5S7 acceptance: e2e per wire API family — a models.json provider
    /// whose `api` ≠ `openai-completions` builds a driver that streams
    /// through its wire API (the E5S6/E5S13 driver machinery), end to end
    /// through `build_driver` + the mock proxy (hermetic — no real
    /// provider traffic). `sse` = a chunked SSE payload; `bytes` = a raw
    /// response (the bedrock AWS event stream).
    async fn e2e_family(
        api: &str,
        sse: Option<&str>,
        bytes: Option<Vec<u8>>,
        expect_path: &str,
        expect_text: &str,
        env: &[(&str, &str)],
    ) {
        // E5S7 fix round 3 (LOW, test-only): only the bedrock family passes
        // env vars (the AWS credential seam); the guard serializes the
        // set_var/build/remove regions against the bedrock rejection
        // tests' remove_var/build regions and drops at the end of the body.
        let _env_guard = (!env.is_empty()).then(lock_aws_env);
        for (k, v) in env {
            std::env::set_var(k, v);
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = match (sse, bytes) {
            (Some(s), None) => {
                crate::provider::mock::start_mock(crate::provider::mock::sse_response(s), tx).await
            }
            (None, Some(b)) => crate::provider::mock::start_mock_bytes(b, tx).await,
            _ => panic!("exactly one response form"),
        };
        let prov = Provider {
            id: "fam".into(),
            base_url: Some(base),
            api: Some(api.into()),
            api_key: Some("fam-key".into()),
            models: vec![Model {
                id: "m1".into(),
                api: api.into(),
                provider: "fam".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let drv = build_driver(&prov, "m1", &tmpdir(), None, &wire())
            .unwrap_or_else(|e| panic!("{api}: build_driver: {e}"));
        let turn = drv
            .complete(
                &[serde_json::json!({"role": "user", "content": "hi"})],
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap_or_else(|e| panic!("{api}: stream: {e}"));
        assert_eq!(turn.text.as_deref(), Some(expect_text), "{api}");
        let rec = rx.recv().await.expect("mock recorded the request");
        let first = rec.lines().next().unwrap_or_default().to_string();
        assert!(first.contains(expect_path), "{api}: {first}");
        for (k, _) in env {
            std::env::remove_var(k);
        }
    }

    /// E5S7: the openai-completions family (the E3S1 baseline — stays
    /// green through the new dispatch).
    #[tokio::test]
    async fn e5s7_e2e_openai_completions_family() {
        e2e_family(
            "openai-completions",
            Some(
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\n\
                 data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\
                 data: [DONE]\n",
            ),
            None,
            "/chat/completions",
            "ok",
            &[],
        )
        .await;
    }

    /// E5S7: the openai-responses family (`POST {base}/responses`).
    #[tokio::test]
    async fn e5s7_e2e_openai_responses_family() {
        e2e_family(
            "openai-responses",
            Some(
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}\n\n\
                 data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":\"msg_1\",\"content_index\":0,\"delta\":\"ok\"}\n\n\
                 data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n",
            ),
            None,
            "/responses",
            "ok",
            &[],
        )
        .await;
    }

    /// E5S7: the anthropic-messages family (`POST {base}/v1/messages`,
    /// x-api-key auth).
    #[tokio::test]
    async fn e5s7_e2e_anthropic_messages_family() {
        e2e_family(
            "anthropic-messages",
            Some(
                "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":4}}}\n\n\
                 event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n\
                 event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n\
                 event: content_block_stop\ndata: {\"index\":0}\n\n\
                 event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
            ),
            None,
            "/v1/messages",
            "ok",
            &[],
        )
        .await;
    }

    /// E5S7: the google-generative-ai family
    /// (`POST {base}/models/{id}:streamGenerateContent?alt=sse`).
    #[tokio::test]
    async fn e5s7_e2e_google_generative_ai_family() {
        e2e_family(
            "google-generative-ai",
            Some(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]}}]}\n\n\
                 data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2,\"totalTokenCount\":7}}\n\n",
            ),
            None,
            "/models/m1:streamGenerateContent",
            "ok",
            &[],
        )
        .await;
    }

    /// E5S7: the mistral-conversations family (`POST {base}/v1/chat/completions`).
    #[tokio::test]
    async fn e5s7_e2e_mistral_conversations_family() {
        e2e_family(
            "mistral-conversations",
            Some(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n\
                 data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                 data: [DONE]\n\n",
            ),
            None,
            "/v1/chat/completions",
            "ok",
            &[],
        )
        .await;
    }

    /// E5S7: the typesafe-system-one family (`POST {base}/systemone`,
    /// the JSON classifier wire).
    #[tokio::test]
    async fn e5s7_e2e_typesafe_system_one_family() {
        let body = r#"{"answers":{"verdict":{"type":"choice","choice":"yes"}},"usage":{"input_tokens":3,"output_tokens":1}}"#;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = crate::provider::mock::start_mock(json_http_response(body), tx).await;
        let prov = Provider {
            id: "fam".into(),
            base_url: Some(base),
            api: Some("typesafe-system-one".into()),
            api_key: Some("fam-key".into()),
            models: vec![Model {
                id: "m1".into(),
                api: "typesafe-system-one".into(),
                provider: "fam".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let drv = build_driver(&prov, "m1", &tmpdir(), None, &wire()).unwrap();
        let turn = drv
            .complete(
                &[serde_json::json!({"role": "user", "content": "hi"})],
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .expect("stream");
        assert_eq!(turn.text.as_deref(), Some("verdict: yes"));
        let rec = rx.recv().await.unwrap();
        assert!(
            rec.lines()
                .next()
                .unwrap_or_default()
                .contains("/systemone"),
            "{rec}"
        );
    }

    /// E5S7: the bedrock-converse-stream family — the env-credential seam
    /// + the provider `baseUrl` endpoint override (the mock), the AWS
    /// event-stream wire (`POST {base}/model/{id}/converse-stream`).
    #[tokio::test]
    async fn e5s7_e2e_bedrock_converse_stream_family() {
        let events = crate::provider::bedrock::tests::event_stream(&[
            ("messageStart", r#"{"messageStart":{"role":"assistant"}}"#),
            (
                "contentBlockDelta",
                r#"{"contentBlockDelta":{"delta":{"text":"ok"}}}"#,
            ),
            (
                "messageStop",
                r#"{"messageStop":{"stopReason":"end_turn"}}"#,
            ),
            (
                "metadata",
                r#"{"metadata":{"usage":{"inputTokens":4,"outputTokens":2}}}"#,
            ),
        ]);
        e2e_family(
            "bedrock-converse-stream",
            None,
            Some(crate::provider::bedrock::tests::raw_response(&events)),
            "/model/m1/converse-stream",
            "ok",
            &[
                ("AWS_ACCESS_KEY_ID", "AKIAEXAMPLE"),
                ("AWS_SECRET_ACCESS_KEY", "secret"),
            ],
        )
        .await;
    }

    /// E5S7: bedrock without the env credentials is a typed error naming
    /// the missing var (no crash, no silent no-auth).
    #[test]
    fn e5s7_bedrock_without_env_credentials_is_typed() {
        // E5S7 fix round 3 (LOW, test-only): hold the env lock for the
        // whole body — every set_var/remove_var/build_driver region below
        // (including the mid-test pair) must be serialized against the
        // sibling bedrock e2e test, which sets the same vars in-process.
        let _guard = lock_aws_env();
        // Hermetic (E5S7 bug round 2, LOW 3): the AWS env creds are
        // removed explicitly — a sibling bedrock e2e test sets them
        // in-process and cargo runs tests in parallel, so the "absent
        // credentials" precondition must be enforced, not assumed.
        std::env::remove_var("AWS_ACCESS_KEY_ID");
        std::env::remove_var("AWS_SECRET_ACCESS_KEY");
        let prov = Provider {
            id: "br".into(),
            base_url: Some("http://x".into()),
            api: Some("bedrock-converse-stream".into()),
            api_key: Some("k".into()),
            models: vec![Model {
                id: "m1".into(),
                api: "bedrock-converse-stream".into(),
                provider: "br".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let e = build_driver(&prov, "m1", &tmpdir(), None, &wire())
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("AWS_ACCESS_KEY_ID") || e.contains("AWS_SECRET_ACCESS_KEY"),
            "{e}"
        );
        // authHeader on the SigV4 wire: typed rejection.
        std::env::set_var("AWS_ACCESS_KEY_ID", "AKIAEXAMPLE");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret");
        let auth = Provider {
            auth_header: Some(true),
            ..prov.clone()
        };
        let e = build_driver(&auth, "m1", &tmpdir(), None, &wire())
            .unwrap_err()
            .to_string();
        assert!(e.contains("SigV4"), "{e}");
        std::env::remove_var("AWS_ACCESS_KEY_ID");
        std::env::remove_var("AWS_SECRET_ACCESS_KEY");
    }

    /// E5S7 bug round 1 (MED 2) regression: a literal `Authorization`
    /// header in the models.json header chain (any case, any layer) is a
    /// typed rejection on the SigV4 bedrock wire — it would ride alongside
    /// the SigV4 `authorization` entry (two Authorization headers → AWS
    /// rejects). Rejected before the AWS env-credential reads (hermetic:
    /// no env vars needed).
    #[test]
    fn e5s7_bedrock_explicit_authorization_header_is_typed() {
        // E5S7 fix round 3 (LOW, test-only): hold the env lock for the
        // whole body — the X-Trace case's remove→build region must be
        // serialized against the sibling bedrock e2e test (the two
        // Authorization-rejection cases bail before the env reads, but
        // guard-to-end-of-body is the simplest invariant).
        let _guard = lock_aws_env();
        let mk = |headers: std::collections::BTreeMap<String, String>| Provider {
            id: "br".into(),
            base_url: Some("http://x".into()),
            api: Some("bedrock-converse-stream".into()),
            api_key: Some("k".into()),
            models: vec![Model {
                id: "m1".into(),
                api: "bedrock-converse-stream".into(),
                provider: "br".into(),
                ..Default::default()
            }],
            headers: Some(headers),
            ..Default::default()
        };
        // Provider-level literal Authorization.
        let e = build_driver(
            &mk([("Authorization".to_string(), "Bearer literal".to_string())].into()),
            "m1",
            &tmpdir(),
            None,
            &wire(),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("SigV4-owned"), "{e}");
        // Case-insensitive (lowercase spelling) — `has_explicit_authorization`
        // matches any case.
        let e = build_driver(
            &mk([("authorization".to_string(), "Bearer literal".to_string())].into()),
            "m1",
            &tmpdir(),
            None,
            &wire(),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("SigV4-owned"), "{e}");
        // A non-Authorization header chain still builds (no false positive)
        // — it fails on the (absent) AWS env credentials instead, proving
        // the chain itself rode through. Hermetic (E5S7 bug round 2,
        // LOW 3): the AWS env creds are removed here — a sibling bedrock
        // e2e test sets them in-process and cargo runs tests in parallel,
        // so the "absent credentials" precondition must be enforced,
        // not assumed (with them set, build_driver returns Ok and the
        // unwrap_err below would panic).
        std::env::remove_var("AWS_ACCESS_KEY_ID");
        std::env::remove_var("AWS_SECRET_ACCESS_KEY");
        let e = build_driver(
            &mk([("X-Trace".to_string(), "t".to_string())].into()),
            "m1",
            &tmpdir(),
            None,
            &wire(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("AWS_ACCESS_KEY_ID") || e.contains("AWS_SECRET_ACCESS_KEY"),
            "{e}"
        );
    }
}
