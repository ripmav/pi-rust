//! Model registry: the bundled upstream catalog (WP-302).
//!
//! Build time: `build.rs` merges the committed `catalog/data/*.json`
//! snapshot into a single JSON blob in OUT_DIR (zero runtime deps on the
//! upstream tree; D14 — the catalog is frozen at the committed snapshot,
//! refreshed only via the re-pin procedure in `catalog/README.md`).
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cost {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
    /// E5S7: upstream `cost.tiers` — request-wide pricing tiers
    /// (models-configuration.md): the highest matching `inputTokensAbove`
    /// threshold applies to the full request (upstream `calculateCost`,
    /// `packages/ai/src/models.ts`). The generated catalog carries them
    /// (e.g. `claude-haiku-5-5`); models.json entries may set them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<CostTier>,
}

/// Upstream `cost.tiers[]` entry: use these rates when the total request
/// input exceeds `inputTokensAbove` (all four rates required upstream).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostTier {
    pub input_tokens_above: u64,
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
}

impl Cost {
    /// The effective rates for one request (upstream `calculateCost` tier
    /// selection): `request_input_tokens` is the request-wide input
    /// (input + cacheRead + cacheWrite); the tier with the highest
    /// `inputTokensAbove` strictly below it wins (ties: the first entry);
    /// no match = the base rates.
    pub fn rates_for(&self, request_input_tokens: u64) -> Cost {
        let mut matched: i64 = -1;
        let mut rates: Option<CostTier> = None;
        for tier in &self.tiers {
            let threshold = tier.input_tokens_above as i64;
            if request_input_tokens as i64 > threshold && threshold > matched {
                rates = Some(tier.clone());
                matched = threshold;
            }
        }
        match rates {
            Some(t) => Cost {
                input: t.input,
                output: t.output,
                cache_read: t.cache_read,
                cache_write: t.cache_write,
                tiers: Vec::new(),
            },
            None => self.clone(),
        }
    }
}

/// Upstream `inputLimits` (models-configuration.md §Input limits):
/// request-size + image caps per model. The generated catalog carries
/// per-model limits; models.json entries and `modelOverrides` may set them.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputLimits {
    /// Maximum serialized provider request size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<ImageLimits>,
}

/// Upstream `inputLimits.images`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageLimits {
    /// Cache-safe resize profile applied before a new image enters
    /// conversation history (pi-rust v0: parsed + validated; enforcement
    /// needs an image codec — no std-first dependency exists yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize: Option<ImageResize>,
    /// Maximum images accepted in one provider message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_message: Option<u64>,
    /// Maximum images accepted across one provider request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_request: Option<u64>,
}

/// Upstream `inputLimits.images.resize`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageResize {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u64>,
    /// Maximum base64-encoded payload size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_quality: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub api: String,
    pub provider: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub input: Vec<String>,
    #[serde(default)]
    pub cost: Cost,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    /// Kept raw for now; consumed by WP-406 (thinking levels).
    #[serde(default)]
    #[serde(rename = "thinkingLevelMap")]
    pub thinking_level_map: Option<serde_json::Value>,
    /// Upstream `Model.type` ("chat"/"image"/"classifier") — E5S17: the
    /// codemode `models.*` catalog access filters on it. Absent in older
    /// catalogs and in models.json extras (default None).
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub model_type: Option<String>,
    /// Upstream `Model.output` — the model's output modalities (the catalog
    /// carries it for the image models, e.g. ["image", "text"]). E5S11:
    /// `models.generateImages()` picks the request `modalities` from it.
    /// Absent everywhere else (default empty, not serialized back).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output: Vec<String>,
    /// E5S13: the upstream `compat` flag set (models-configuration.md
    /// §Compatibility) — the generated catalog carries the per-model
    /// defaults; models.json entries override per field (resolved in
    /// `crate::provider::compat::resolve`). Upstream compat fields outside
    /// the typed subset are ignored at parse time (forward compat).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<crate::provider::compat::Compat>,
    /// E5S13: upstream `promptCache` — best-effort prompt-cache lifetime in
    /// seconds per retention tier (models.md: warming is eligible only for
    /// tiers with a known lifetime; the v0 slice carries the data — the
    /// warming scheduler itself is not ported).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<PromptCache>,
    /// Upstream `samplingParams` — fields merged into every request body
    /// (OpenAI-compatible APIs only; E5S13's temperature source). Not
    /// present in the generated catalog; set by models.json entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<serde_json::Value>,
    /// E5S7: upstream `samplingParamsByThinkingLevel` — per-level sampling
    /// params merged over `samplingParams` when that thinking level is
    /// active (models-configuration.md; E5S2's level seam). models.json
    /// entries + `modelOverrides` only; the generated catalog carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params_by_thinking_level: Option<serde_json::Value>,
    /// E5S7: upstream `inputLimits` — request-size + image caps
    /// (models-configuration.md §Input limits). The generated catalog
    /// carries per-model limits (enforced at the `model_call` seam);
    /// models.json entries and `modelOverrides` may set them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<InputLimits>,
    /// E5S7: upstream model `headers` — request headers (values resolve
    /// like `apiKey`; `!command` is a typed rejection — D12). The generated
    /// catalog carries them for a few providers (e.g. github-copilot);
    /// models.json entries + `modelOverrides` may set them. Consumed by
    /// `models_json::build_driver` (the header chain rides the driver).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
}

/// Upstream `promptCache` (models-configuration.md): best-effort prompt
/// cache lifetime in seconds for the short and long retention tiers.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCache {
    #[serde(default)]
    pub short: Option<u64>,
    #[serde(default)]
    pub long: Option<u64>,
}

/// Resolution key: `provider/modelId`.
pub type ModelKey = String;

pub struct ModelRegistry {
    by_key: BTreeMap<ModelKey, Model>,
}

/// The bundled catalog, parsed once and shared (the 1.1 MB JSON catalog
/// expands to several MB of heap — never hold a second copy, WP-1401
/// bench regression: a per-run clone doubled idle RSS).
fn bundled_shared() -> &'static Arc<ModelRegistry> {
    static ONCE: OnceLock<Arc<ModelRegistry>> = OnceLock::new();
    ONCE.get_or_init(|| {
        let raw: BTreeMap<String, Model> =
            serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/models.json"))).unwrap();
        Arc::new(ModelRegistry {
            by_key: raw.into_iter().collect(),
        })
    })
}

impl ModelRegistry {
    /// The bundled catalog, parsed once (1.1 MB JSON, a few ms).
    pub fn bundled() -> &'static ModelRegistry {
        bundled_shared().as_ref()
    }

    /// The bundled catalog as a shared `Arc` (WP-1401: the effective
    /// registry when no models.json extras exist — no clone).
    pub fn bundled_arc() -> Arc<ModelRegistry> {
        bundled_shared().clone()
    }

    /// Read by the in-crate tests (bundled count).
    #[allow(dead_code)]
    pub fn count(&self) -> usize {
        self.by_key.len()
    }

    pub fn resolve(&self, provider: &str, id: &str) -> Option<&Model> {
        self.by_key.get(&format!("{provider}/{id}"))
    }

    /// E5S7: mutable access by `provider/id` key — the models.json
    /// `modelOverrides` layer applies over the effective registry
    /// (upstream `applyModelOverride`, provider-composer.ts).
    pub fn get_model_mut(&mut self, key: &str) -> Option<&mut Model> {
        self.by_key.get_mut(key)
    }

    /// Every distinct provider in the catalog, sorted.
    pub fn providers(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.by_key.values().map(|m| m.provider.as_str()).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    pub fn models_of(&self, provider: &str) -> Vec<&Model> {
        self.by_key
            .values()
            .filter(|m| m.provider == provider)
            .collect()
    }

    /// Every model in the catalog (E5S12: `--list-models` / `--models`
    /// scope resolution), in `provider/id` key order.
    pub fn all_models(&self) -> impl Iterator<Item = &Model> + '_ {
        self.by_key.values()
    }

    /// The catalog with extra models merged in (WP-1401/E3S1: models.json
    /// core-native models). An extra never replaces a bundled entry — the
    /// bundled catalog wins per model id (documented v0 limit, E2S1).
    /// Clones the whole map — only called when extras exist (the caller
    /// uses [`Self::bundled_arc`] otherwise, to keep a single catalog copy
    /// in memory).
    pub fn merged_with(&self, extra: &[Model]) -> ModelRegistry {
        let mut by_key = self.by_key.clone();
        for m in extra {
            by_key
                .entry(format!("{}/{}", m.provider, m.id))
                .or_insert(m.clone());
        }
        ModelRegistry { by_key }
    }

    /// E5S7 bug round 1 (LOW 7): replacement insert — the entry REPLACES
    /// any entry under the same `provider/id` key (upstream
    /// `applyModelsJson`: `models[existingIndex] = model`). Used for the
    /// gateway-provider ids where `ModelsJson::owner` gives the wire to
    /// the models.json entry (E5S6 precedence over a colliding bundled
    /// id): the effective registry must match the wire owner — cost,
    /// compaction window, `inputLimits` and set_model validation all
    /// resolve here (`ModelsJson::effective_registry`).
    pub fn set_model(&mut self, m: Model) {
        self.by_key.insert(format!("{}/{}", m.provider, m.id), m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_dir() -> std::path::PathBuf {
        // D14: the committed snapshot is the source of truth — the upstream
        // tree's data dir is regenerated from the live models.dev API and
        // may legitimately differ (that drift is the point of the freeze;
        // refreshing is the re-pin procedure in catalog/README.md).
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("catalog/data")
    }

    #[test]
    fn bundled_count_matches_committed_snapshot() {
        // Pins the bundled registry to the committed catalog/data snapshot
        // (catches merge-semantics divergence between build.rs and this
        // counting — e.g. the dedupe rule below). Unique `provider/id`
        // keys: upstream lists one model under several
        // api groups (e.g. openai-completions + openai-responses); the
        // registry dedupes per provider/id (api variants matter only for
        // driver dispatch, M4).
        let mut keys = std::collections::BTreeSet::new();
        for f in std::fs::read_dir(data_dir())
            .unwrap()
            .filter_map(|e| e.ok())
        {
            let name = f.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') && f.path().extension().is_some_and(|e| e == "json") {
                let provider = name.trim_end_matches(".json").to_string();
                let v: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(f.path()).unwrap()).unwrap();
                for models in v.as_object().unwrap().values() {
                    for e in models.as_object().unwrap().values() {
                        let id = e
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        keys.insert(format!("{provider}/{id}"));
                    }
                }
            }
        }
        assert_eq!(
            ModelRegistry::bundled().count(),
            keys.len(),
            "catalog drift vs the committed snapshot (catalog/data)"
        );
    }

    #[test]
    fn resolves_anthropic_entry_with_fields() {
        let m = ModelRegistry::bundled()
            .resolve("anthropic", "claude-fable-5")
            .expect("claude-fable-5");
        assert_eq!(m.context_window, Some(1000000));
        assert_eq!(m.max_tokens, Some(128000));
        assert!(m.reasoning);
        assert_eq!(m.cost.input, 10.0);
        assert_eq!(m.input, vec!["text", "image"]);
    }

    #[test]
    fn resolves_groq_compat_entry() {
        let m = ModelRegistry::bundled()
            .resolve("groq", "llama-3.1-8b-instant")
            .expect("llama-3.1-8b-instant");
        assert_eq!(m.context_window, Some(131072));
        assert!(!m.reasoning);
    }

    #[test]
    fn unknown_model_is_none_and_provider_list_sane() {
        let r = ModelRegistry::bundled();
        assert!(r.resolve("anthropic", "no-such-model").is_none());
        let provs = r.providers();
        assert!(
            provs.contains(&"anthropic") && provs.contains(&"openai") && provs.contains(&"groq")
        );
        assert!(!r.models_of("anthropic").is_empty());
    }

    /// E5S7 bug round 1 (LOW 7): `set_model` REPLACES the entry under a
    /// key (the gateway-collision rule of `ModelsJson::effective_registry`
    /// — upstream `applyModelsJson`'s `models[existingIndex] = model`).
    #[test]
    fn set_model_replaces_an_existing_entry() {
        let mut reg = ModelRegistry::bundled().merged_with(&[]);
        let bundled_cw = reg.resolve("opencode", "beam-free").unwrap().context_window;
        let mut repl = reg.resolve("opencode", "beam-free").unwrap().clone();
        repl.context_window = Some(4242);
        reg.set_model(repl);
        assert_eq!(
            reg.resolve("opencode", "beam-free").unwrap().context_window,
            Some(4242)
        );
        // A fresh key inserts like any map insert.
        let mut fresh = Model {
            id: "brand-new".into(),
            api: "openai-completions".into(),
            provider: "opencode".into(),
            ..Default::default()
        };
        fresh.context_window = Some(1);
        reg.set_model(fresh);
        assert!(reg.resolve("opencode", "brand-new").is_some());
        // The bundled value is distinct (the replacement is observable).
        assert_ne!(bundled_cw, Some(4242));
    }

    /// E5S11 (acceptance 3): the frozen snapshot carries the classifier and
    /// image model roles — counted the same way as the bundled-count pin
    /// (unique `provider/id` keys over `catalog/data/*.json`): 73
    /// classifiers (typesafe, openrouter, vercel-ai-gateway, opencode,
    /// cloudflare-workers-ai, github-copilot) and 72 image models (all
    /// openrouter) survive the registry's per-`provider/id` dedupe (the
    /// build.rs merge, last group wins). The audit's dynamic upstream counts
    /// were 81/74; the frozen 2026-11-16 snapshot carries 74/72 classifier/
    /// image entries, and 6 ids ride two api groups — `openai/gpt-6-luna`
    /// (classifier + chat: the chat twin wins the merge, so the registry
    /// exposes it as chat) and 5 `openrouter` ids (chat + image: the image
    /// group is last, so they keep the image role).
    #[test]
    fn classifier_and_image_roles_match_the_snapshot() {
        // Mirror the build.rs merge exactly: name-sorted files, group/entry
        // order as parsed, LAST occurrence of a `provider/id` key wins.
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(data_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                !name.starts_with('.') && p.extension().is_some_and(|e| e == "json")
            })
            .collect();
        files.sort();
        let mut last_type: BTreeMap<String, Option<String>> = BTreeMap::new();
        for path in files {
            let provider = path.file_stem().unwrap().to_string_lossy().to_string();
            let v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            for models in v.as_object().unwrap().values() {
                for e in models.as_object().unwrap().values() {
                    let id = e
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    last_type.insert(
                        format!("{provider}/{id}"),
                        e.get("type")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string),
                    );
                }
            }
        }
        let classifier = last_type
            .values()
            .filter(|t| t.as_deref() == Some("classifier"))
            .count();
        let image = last_type
            .values()
            .filter(|t| t.as_deref() == Some("image"))
            .count();
        let r = ModelRegistry::bundled();
        let of_type = |t: &str| {
            r.all_models()
                .filter(|m| m.model_type.as_deref() == Some(t))
                .count()
        };
        assert_eq!(of_type("classifier"), classifier);
        assert_eq!(of_type("image"), image);
        // The pinned snapshot counts (the audit's frozen-catalog row, after
        // the per-`provider/id` dedupe — see the doc comment).
        assert_eq!(classifier, 73, "classifier entries in the frozen catalog");
        assert_eq!(image, 72, "image entries in the frozen catalog");
        // The gpt-6-luna classifier entry is shadowed by its chat twin in the
        // merge — the registry exposes it as chat (the documented dedupe).
        assert_eq!(
            r.resolve("openai", "gpt-6-luna")
                .and_then(|m| m.model_type.as_deref()),
            Some("chat")
        );
    }

    /// E5S11: the registry resolves the classifier/image entries the
    /// codemode `models.classify()`/`models.generateImages()` seams consume
    /// (the `ctx.modelRegistry` resolution): the flagship classifier
    /// (`typesafe/jev-latest`, typesafe-system-one wire) and an image model
    /// (`openrouter/google/gemini-2.5-flash-image`, openrouter-images wire
    /// with the output modalities the request `modalities` read from).
    #[test]
    fn resolves_classifier_and_image_entries() {
        let r = ModelRegistry::bundled();
        let jev = r.resolve("typesafe", "jev-latest").expect("jev-latest");
        assert_eq!(jev.model_type.as_deref(), Some("classifier"));
        assert_eq!(jev.api, "typesafe-system-one");
        assert_eq!(jev.base_url.as_deref(), Some("https://api.typesafe.ai/v1/"));
        let painter = r
            .resolve("openrouter", "google/gemini-2.5-flash-image")
            .expect("gemini-2.5-flash-image");
        assert_eq!(painter.model_type.as_deref(), Some("image"));
        assert_eq!(painter.api, "openrouter-images");
        assert_eq!(
            painter.output,
            vec!["image".to_string(), "text".to_string()]
        );
        // A chat model carries no output modalities (the field stays empty).
        let chat = r
            .resolve("anthropic", "claude-fable-5")
            .expect("claude-fable-5");
        assert!(chat.output.is_empty());
    }
}
