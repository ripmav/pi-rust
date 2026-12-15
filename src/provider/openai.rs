//! OpenAI-compatible `chat/completions` driver (streaming, tool calls).
//! Covers OpenAI itself, local servers, and compatible endpoints (solheim/qwen-style)
//! via `base_url`. The conversation arrives in pi format; tools come from the
//! system message's `toolsAdded` (built by `build_conversation`).
//! E5S13: the typed `compat` surface is honored here (thinking formats,
//! mid-convo system collapse, Anthropic-style cache-control markers, session
//! affinity headers, prompt-cache key/retention) + the upstream
//! `samplingParams` merge (the temperature source) + the policy-driven retry.
use crate::model::{AssistantTurn, ModelDriver, StreamDelta, ToolCallSpec};
use crate::provider::compat::{self, Compat, SessionAffinityFormat};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

#[derive(Debug)]
pub struct OpenAiDriver {
    base_url: String,
    api_key: String,
    model: String,
    /// Azure variant: deployment path + `api-version` query param and the
    /// `api-key` header instead of bearer (upstream azure-openai-config.ts).
    azure: Option<(String, String)>,
    client: reqwest::Client,
    /// E5S2: thinking metadata (catalog) + the active thinking level
    /// (shared slot — the driver is an `Arc`, swapped per model).
    pub meta: super::ThinkingMeta,
    pub thinking: Arc<RwLock<Option<String>>>,
    /// E5S13: the resolved compat surface (catalog + models.json).
    compat: Compat,
    /// E5S13: the upstream `samplingParams` (models.json) — merged into
    /// every request body (upstream `buildParams`, last — the temperature
    /// source of the E4S2 stream fields).
    sampling_params: Option<Value>,
    /// E5S7: the upstream `samplingParamsByThinkingLevel` (models.json) —
    /// the active thinking level's params merge over `samplingParams`
    /// (models-configuration.md; the E5S2 level seam).
    sampling_params_by_level: Option<Value>,
    /// E5S7: the models.json header chain (provider/model headers +
    /// `authHeader` — resolved values); an explicit `authorization`
    /// entry replaces the driver's default bearer.
    extra_headers: BTreeMap<String, String>,
    /// E5S13: the retry policy (settings `retry.*`).
    retry: super::RetryPolicy,
    /// E5S13: `(cache active, long retention)` — `cacheWarming` settings +
    /// `PI_CACHE_RETENTION`.
    cache: (bool, bool),
    /// E5S13: the session id (session affinity + prompt-cache key).
    session_id: Arc<RwLock<Option<String>>>,
}

impl OpenAiDriver {
    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        Self {
            base_url,
            api_key,
            model,
            azure: None,
            client: reqwest::Client::new(),
            meta: super::ThinkingMeta::default(),
            thinking: Arc::new(RwLock::new(None)),
            compat: Compat::default(),
            sampling_params: None,
            sampling_params_by_level: None,
            extra_headers: BTreeMap::new(),
            retry: super::RetryPolicy::default(),
            cache: (true, false),
            session_id: Arc::new(RwLock::new(None)),
        }
    }

    /// E5S2: attach the catalog thinking metadata + the current level
    /// (called from `build_provider`; tests use it directly).
    pub fn with_thinking(mut self, meta: super::ThinkingMeta, level: Option<String>) -> Self {
        self.meta = meta;
        self.thinking = Arc::new(RwLock::new(level));
        self
    }

    /// E5S13: the resolved compat surface (called from `build_provider`).
    pub fn with_compat(mut self, compat: Compat) -> Self {
        self.compat = compat;
        self
    }

    /// E5S13: the upstream `samplingParams` (models.json).
    pub fn with_sampling_params(mut self, params: Option<Value>) -> Self {
        self.sampling_params = params;
        self
    }

    /// E5S7: the upstream `samplingParamsByThinkingLevel` (models.json).
    pub fn with_sampling_params_by_thinking_level(mut self, params: Option<Value>) -> Self {
        self.sampling_params_by_level = params;
        self
    }

    /// E5S7: the models.json header chain (resolved values ride the
    /// request; an explicit `authorization` entry replaces the bearer).
    pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.extra_headers = headers;
        self
    }

    /// E5S13: the retry policy (settings `retry.*`).
    pub fn with_retry(mut self, retry: super::RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// E5S13: `(cache active, long retention)` from `cacheWarming` +
    /// `PI_CACHE_RETENTION`.
    pub fn with_cache(mut self, active: bool, long: bool) -> Self {
        self.cache = (active, long);
        self
    }

    /// E5S13: the session id (session affinity headers + prompt-cache key).
    pub fn set_session_id(&self, session_id: Option<&str>) {
        *self.session_id.write().unwrap() = session_id.map(str::to_string);
    }

    /// The driver's base URL (E5S6 slice b: read by the in-crate dispatch
    /// table test, which pins it against the catalog snapshot).
    #[allow(dead_code)]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// E5S2: set the active thinking level (shared slot; `None` = off).
    pub fn set_thinking_level(&self, level: Option<&str>) {
        *self.thinking.write().unwrap() = level.map(str::to_string);
    }

    /// `deployment` replaces the model in the URL path (the body keeps the
    /// catalog model id, per upstream `withDeploymentName`).
    pub fn new_azure(
        base_url: String,
        api_key: String,
        model: String,
        deployment: String,
        api_version: String,
    ) -> Self {
        Self {
            base_url,
            api_key,
            model,
            azure: Some((deployment, api_version)),
            client: reqwest::Client::new(),
            meta: super::ThinkingMeta::default(),
            thinking: Arc::new(RwLock::new(None)),
            compat: Compat::default(),
            sampling_params: None,
            sampling_params_by_level: None,
            extra_headers: BTreeMap::new(),
            retry: super::RetryPolicy::default(),
            cache: (true, false),
            session_id: Arc::new(RwLock::new(None)),
        }
    }

    fn text_of(v: Option<&Value>) -> String {
        match v {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        }
    }

    fn map_messages(convo: &[Value]) -> Vec<Value> {
        let mut out = Vec::new();
        for m in convo {
            match m.get("role").and_then(Value::as_str) {
                Some("system") => {
                    if let Some(c) = m.get("content").and_then(Value::as_str) {
                        out.push(json!({"role":"system","content":c}));
                    }
                }
                Some("user") => {
                    // Images: pi-ai image blocks -> OpenAI `image_url` data-URL
                    // parts (S8); text stays a string when there are no images.
                    let images: Vec<(String, String)> = m
                        .get("content")
                        .and_then(Value::as_array)
                        .map(|blocks| {
                            blocks
                                .iter()
                                .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                                .filter_map(|b| {
                                    Some((
                                        b.get("mimeType")
                                            .and_then(Value::as_str)
                                            .unwrap_or("image/png")
                                            .to_string(),
                                        b.get("data").and_then(Value::as_str)?.to_string(),
                                    ))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if images.is_empty() {
                        out.push(json!({"role":"user","content":Self::text_of(m.get("content"))}));
                    } else {
                        let mut parts: Vec<Value> = Vec::new();
                        let text = Self::text_of(m.get("content"));
                        if !text.is_empty() {
                            parts.push(json!({"type":"text","text":text}));
                        }
                        for (mime, data) in &images {
                            parts.push(json!({"type":"image_url","image_url":{"url":format!("data:{mime};base64,{data}")}}));
                        }
                        out.push(json!({"role":"user","content":parts}));
                    }
                }
                Some("assistant") => {
                    let mut text = String::new();
                    let mut tool_calls = Vec::new();
                    if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                        for b in blocks {
                            match b.get("type").and_then(Value::as_str) {
								Some("text") => {
									let t = b.get("text").and_then(Value::as_str).unwrap_or_default();
									if !text.is_empty() {
										text.push(' ');
									}
									text.push_str(t);
								}
								Some("toolCall") => tool_calls.push(json!({
									"id": b.get("id").cloned().unwrap_or(Value::Null),
									"type": "function",
									"function": {
										"name": b.get("name").cloned().unwrap_or(Value::Null),
										"arguments": b.get("input").or_else(|| b.get("arguments")).map(|v| v.to_string()).unwrap_or_default(),
									},
								})),
								_ => {}
							}
                        }
                    }
                    let mut msg = json!({"role":"assistant","content": if text.is_empty() { Value::Null } else { Value::String(text) }});
                    if !tool_calls.is_empty() {
                        msg["tool_calls"] = json!(tool_calls);
                    }
                    out.push(msg);
                }
                Some("toolResult") => out.push(json!({
                    "role": "tool",
                    "tool_call_id": m.get("toolCallId").cloned().unwrap_or(Value::Null),
                    "content": Self::text_of(m.get("content")),
                })),
                _ => {} // custom/unknown roles are skipped in v0
            }
        }
        out
    }

    fn tools_from(convo: &[Value]) -> Vec<Value> {
        let defs = convo
            .iter()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("system"))
            .and_then(|m| m.get("toolsAdded").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        defs.iter()
            .filter_map(|d| {
                d.get("name").and_then(Value::as_str).map(|name| {
					json!({
						"type": "function",
						"function": {
							"name": name,
							"description": d.get("description").cloned().unwrap_or(Value::Null),
							"parameters": d.get("parameters").cloned().unwrap_or(json!({"type":"object"})),
						},
					})
				})
            })
            .collect()
    }

    /// E5S13: the effective session-affinity configuration (upstream
    /// auto-detection: sent for OpenRouter endpoints with the openrouter
    /// format, off/openai otherwise). `None` = no affinity headers.
    fn affinity_format(&self) -> Option<(SessionAffinityFormat, Option<String>)> {
        let openrouter = self.base_url.contains("openrouter");
        let send = self
            .compat
            .send_session_affinity_headers
            .unwrap_or(openrouter);
        if !send {
            return None;
        }
        let fmt = self
            .compat
            .session_affinity_format
            .unwrap_or(if openrouter {
                SessionAffinityFormat::Openrouter
            } else {
                SessionAffinityFormat::Openai
            });
        Some((fmt, self.session_id.read().unwrap().clone()))
    }

    /// E5S13: upstream `applyAnthropicCacheControl` on the completions wire
    /// (`cacheControlFormat: "anthropic"`): `cache_control` markers on the
    /// leading system message, the last tool definition and the last
    /// conversation message's text content.
    fn apply_anthropic_cache_control(messages: &mut [Value], tools: &mut [Value], cc: &Value) {
        if let Some(m) = messages.iter_mut().find(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("system") | Some("developer")
            )
        }) {
            Self::add_cc_to_text_content(m, cc);
        }
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = cc.clone();
        }
        for m in messages.iter_mut().rev() {
            if matches!(
                m.get("role").and_then(Value::as_str),
                Some("user") | Some("assistant") | Some("tool")
            ) && Self::add_cc_to_text_content(m, cc)
            {
                break;
            }
        }
    }

    /// Upstream `addCacheControlToTextContent`: a non-empty string content
    /// becomes a single text block carrying the marker; an array content
    /// gets the marker on its last text part.
    fn add_cc_to_text_content(m: &mut Value, cc: &Value) -> bool {
        match m.get("content") {
            Some(Value::String(s)) if !s.is_empty() => {
                let text = s.clone();
                m["content"] = json!([{"type":"text","text":text,"cache_control":cc}]);
                true
            }
            Some(Value::Array(_)) => {
                let idx = m["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rposition(|p| p.get("type").and_then(Value::as_str) == Some("text"));
                match idx {
                    Some(i) => {
                        m["content"][i]["cache_control"] = cc.clone();
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        }
    }

    async fn complete_impl<'a>(
        &'a self,
        convo: &'a [Value],
        mut on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Result<AssistantTurn> {
        // E5S13: mid-convo system messages — the flag false (default)
        // collapses later system messages into the leading one (upstream
        // `collapseSystemMessages`).
        let collapsed;
        let convo: &[Value] = if self.compat.mid_convo_system_messages() {
            convo
        } else {
            collapsed = compat::collapse_system_messages(convo);
            &collapsed
        };
        let mut tools = Self::tools_from(convo);
        let mut messages = Self::map_messages(convo);
        // E5S13: the cache state (cacheWarming + PI_CACHE_RETENTION).
        let cache_active = self.cache.0;
        let long = self.cache.1 && self.compat.long_cache_retention_or(false);
        let session = self.session_id.read().unwrap().clone();
        // E5S13: cacheControlFormat "anthropic" markers on the wire.
        if cache_active
            && self.compat.cache_control_format == Some(compat::CacheControlFormat::Anthropic)
        {
            let mut cc = json!({"type": "ephemeral"});
            if long {
                cc["ttl"] = json!("1h");
            }
            Self::apply_anthropic_cache_control(&mut messages, &mut tools, &cc);
        }
        let mut body = json!({"model":self.model,"stream":true,"stream_options":{"include_usage":true},"messages":messages});
        // E5S2 + E5S13: thinking-level wire parameter (the `thinkingFormat`
        // compat variants; typed no-op for non-reasoning models / level off).
        let level = self.thinking.read().unwrap().clone();
        if let Some(fields) =
            super::openai_thinking_fields(&self.meta, level.as_deref(), &self.compat)
        {
            for (k, v) in fields {
                body[k] = v;
            }
        }
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }
        // E5S13: prompt-cache key / retention (upstream `buildParams`).
        if cache_active {
            let mode = self
                .compat
                .prompt_cache_key_mode
                .unwrap_or(compat::PromptCacheKeyMode::Auto);
            let supports_key = match mode {
                compat::PromptCacheKeyMode::Disabled => false,
                compat::PromptCacheKeyMode::Enabled => true,
                compat::PromptCacheKeyMode::Auto => {
                    self.base_url.contains("api.openai.com") || long
                }
            };
            if supports_key {
                if let Some(key) = compat::clamp_prompt_cache_key(session.as_deref()) {
                    body["prompt_cache_key"] = json!(key);
                }
            }
            if long {
                body["prompt_cache_retention"] = json!("24h");
            }
        }
        // E5S13: the upstream `samplingParams` merge — last, so the model's
        // sampling parameters override named request fields (upstream
        // `Object.assign(params, samplingParams)`); the temperature source.
        if let Some(params) = self.sampling_params.as_ref().and_then(Value::as_object) {
            for (k, v) in params {
                body[k] = v.clone();
            }
        }
        // E5S7: `samplingParamsByThinkingLevel` — the active level's params
        // merge over `samplingParams` (upstream: per-level over base; the
        // level rides the driver slot — "off" uses the map's "off" entry).
        // E5S7 bug round 1 (LOW 4): a default run (no `--thinking`, no
        // `defaultThinkingLevel`) leaves the slot `None` (`apply_thinking_
        // to_driver` only sets when `Some`) — the map's "off" entry must
        // still apply (upstream: the default level IS "off"; the two
        // spellings of off must not diverge).
        let effective_level = level.as_deref().unwrap_or("off");
        if let Some(by_level) = self
            .sampling_params_by_level
            .as_ref()
            .and_then(Value::as_object)
        {
            if let Some(params) = by_level.get(effective_level).and_then(Value::as_object) {
                for (k, v) in params {
                    body[k] = v.clone();
                }
            }
        }
        let (url, use_azure_key) = match &self.azure {
            Some((dep, ver)) => (
                format!(
                    "{}/deployments/{}/chat/completions?api-version={}",
                    self.base_url.trim_end_matches('/'),
                    dep,
                    ver
                ),
                true,
            ),
            None => (
                format!("{}/chat/completions", self.base_url.trim_end_matches('/')),
                false,
            ),
        };
        // E5S13: session-affinity headers from the session id.
        let affinity = self.affinity_format();
        let resp = super::send_with_retry_with(
            || {
                let mut req = self.client.post(&url).json(&body);
                // E5S7: the models.json header chain; an explicit
                // `authorization` entry (authHeader) replaces the driver's
                // default auth instead of duplicating it.
                if use_azure_key {
                    req = req.header("api-key", &self.api_key);
                } else if !super::has_explicit_authorization(&self.extra_headers) {
                    req = req.bearer_auth(&self.api_key);
                }
                req = super::apply_extra_headers(req, &self.extra_headers);
                if let Some((fmt, Some(session_id))) = &affinity {
                    for (name, value) in compat::affinity_headers(*fmt, session_id) {
                        req = req.header(name, value);
                    }
                }
                req
            },
            &self.retry,
        )
        .await
        .map_err(|f| anyhow::anyhow!("{}", f.message("openai")))?;
        let mut text = String::new();
        let mut text_started = false;
        let mut thinking = String::new(); // E5S2
        let mut usage = crate::model::Usage::default();
        // index -> (id, name, accumulated argument JSON string)
        let mut calls: BTreeMap<u32, (String, String, String)> = BTreeMap::new();
        let mut buf = String::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("openai stream error")?;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].to_string();
                buf.drain(..=pos);
                let line = line.trim_end_matches('\r').trim();
                let Some(payload) = line.strip_prefix("data:") else {
                    continue;
                };
                let payload = payload.trim();
                if payload == "[DONE]" {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                if let Some(err) = v.get("error") {
                    bail!("openai stream error: {err}");
                }
                if let Some(u) = v.get("usage") {
                    usage.input = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                    usage.output = u
                        .get("completion_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    usage.cache_read = u
                        .pointer("/prompt_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
                let Some(delta) = v.pointer("/choices/0/delta") else {
                    continue;
                };
                if let Some(t) = delta.get("content").and_then(Value::as_str) {
                    if !text_started {
                        text_started = true;
                        on_delta(StreamDelta::TextStart { index: 0 });
                    }
                    text.push_str(t);
                    on_delta(StreamDelta::TextDelta {
                        index: 0,
                        delta: t.to_string(),
                    }); // WP-603: TUI renders tokens as they arrive
                }
                // E5S2: reasoning content streams (OpenAI: `reasoning` or
                // `reasoning_content`, depending on the model family).
                if let Some(t) = delta
                    .get("reasoning")
                    .or_else(|| delta.get("reasoning_content"))
                    .and_then(Value::as_str)
                {
                    thinking.push_str(t);
                    on_delta(StreamDelta::ThinkingDelta {
                        delta: t.to_string(),
                    });
                }
                if let Some(items) = delta.get("tool_calls").and_then(Value::as_array) {
                    for c in items {
                        let idx = c.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let e = calls.entry(idx).or_default();
                        let (had_id, had_name) = (!e.0.is_empty(), !e.1.is_empty());
                        if let Some(id) = c.get("id").and_then(Value::as_str) {
                            e.0 = id.to_string();
                        }
                        if let Some(n) = c.pointer("/function/name").and_then(Value::as_str) {
                            e.1 = n.to_string();
                        }
                        let fragment = c
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let first_seen =
                            (!had_id || !had_name) && !e.0.is_empty() && !e.1.is_empty();
                        if first_seen {
                            // WP-802: toolcall_start once id + name are known
                            // (the content index offsets past a text block);
                            // the same chunk's arguments fragment is the
                            // initial partial the upstream `start` event sees.
                            if let Some(f) = &fragment {
                                e.2.push_str(f);
                            }
                            let ci = if text.is_empty() { idx } else { idx + 1 };
                            let initial = if e.2.trim().is_empty() {
                                None
                            } else {
                                serde_json::from_str::<Value>(e.2.as_str()).ok()
                            };
                            on_delta(StreamDelta::ToolCallStart {
                                index: ci,
                                id: e.0.clone(),
                                name: e.1.clone(),
                                initial_args: initial.unwrap_or(Value::Null),
                            });
                        }
                        if let Some(f) = &fragment {
                            if !first_seen {
                                e.2.push_str(f);
                            }
                            let ci = if text.is_empty() { idx } else { idx + 1 };
                            on_delta(StreamDelta::ToolCallDelta {
                                index: ci,
                                delta: f.clone(),
                            });
                        }
                    }
                }
            }
        }
        // WP-802: stream-end events (upstream `assistantMessageEvent` parity).
        if text_started {
            on_delta(StreamDelta::TextEnd {
                index: 0,
                content: text.clone(),
            });
        }
        for (idx, (id, name, args)) in &calls {
            let parsed = if args.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(args).unwrap_or(json!({}))
            };
            let ci = if text.is_empty() { *idx } else { *idx + 1 };
            on_delta(StreamDelta::ToolCallEnd {
                index: ci,
                tool_call: json!({"type":"toolCall","id":id,"name":name,"arguments":parsed}),
            });
        }
        let tool_calls = calls
            .into_iter()
            .map(|(_, (id, name, args))| ToolCallSpec {
                id,
                name,
                input: if args.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&args).unwrap_or(json!({}))
                },
            })
            .collect();
        // E5S2: close the thinking run (no signature on this wire).
        if !thinking.is_empty() {
            on_delta(StreamDelta::ThinkingEnd {
                content: thinking.clone(),
                signature: None,
            });
        }
        Ok(AssistantTurn {
            text: if text.is_empty() { None } else { Some(text) },
            tool_calls,
            usage,
            thinking: (!thinking.is_empty()).then(|| thinking.clone()),
            thinking_signature: None,
        })
    }
}

impl ModelDriver for OpenAiDriver {
    fn complete<'a>(
        &'a self,
        convo: &'a [Value],
        on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Result<AssistantTurn>> + Send + 'a>> {
        Box::pin(async move { self.complete_impl(convo, on_delta).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::mock;

    #[tokio::test]
    async fn maps_conversation_tools_and_auth() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sse = concat!(
			"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"}}]}\n",
			"\n",
			"data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n",
			"\n",
			"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc_1\",\"type\":\"function\",\"function\":{\"name\":\"hello\",\"arguments\":\"{\\\"na\"}}]}}]}\n",
			"\n",
			"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"me\\\":\\\"X\\\"}\"}}]}}]}\n",
			"\n",
			"data: [DONE]\n",
			"\n",
		);
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into());
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.text.as_deref(), Some("Hello"));
        assert_eq!(
            turn.tool_calls,
            vec![ToolCallSpec {
                id: "tc_1".into(),
                name: "hello".into(),
                input: json!({"name":"X"})
            }]
        );
    }

    #[tokio::test]
    async fn emits_one_delta_per_sse_text_chunk() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"}}]}
",
            "\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}
",
            "\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" world\"}}]}
",
            "\n",
            "data: [DONE]
",
            "\n",
        );
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into());
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let got2 = got.clone();
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(move |ev: crate::model::StreamDelta| {
                    if let crate::model::StreamDelta::TextDelta { delta, .. } = &ev {
                        got2.lock().unwrap().push(delta.clone());
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(turn.text.as_deref(), Some("Hello world"));
        // WP-603: one delta per streamed chunk, in order.
        assert_eq!(
            *got.lock().unwrap(),
            vec!["Hel".to_string(), "lo".to_string(), " world".to_string()]
        );
    }

    #[tokio::test]
    async fn captures_usage_and_requests_include_usage() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sse = concat!(
			"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]}\n",
			"\n",
			"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":3}}}\n",
			"\n",
			"data: [DONE]\n",
			"\n",
		);
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into());
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.usage.input, 11);
        assert_eq!(turn.usage.output, 7);
        assert_eq!(turn.usage.cache_read, 3);
        let recorded = rx.recv().await.unwrap();
        assert!(recorded.contains("include_usage"), "{recorded}");
    }

    #[tokio::test]
    async fn non_2xx_maps_to_error() {
        let body = r#"{"error":{"message":"boom"}}"#;
        let resp = format!("HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(resp, tx).await;
        // The error mapping is what's under test — the retry is pinned off
        // so the test stays fast (the policy itself has its own tests).
        let d =
            OpenAiDriver::new(base, "k".into(), "m".into()).with_retry(super::super::RetryPolicy {
                enabled: false,
                ..Default::default()
            });
        let err = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("500"), "{err}");
        assert!(err.contains("boom"), "{err}");
    }

    #[test]
    fn user_image_becomes_data_url_part() {
        let convo = vec![json!({"role":"user","content":[
            {"type":"text","text":"describe"},
            {"type":"image","mimeType":"image/png","data":"aW1hZ2U="}
        ]})];
        let msgs = OpenAiDriver::map_messages(&convo);
        assert_eq!(
            msgs[0]["content"],
            json!([
                {"type":"text","text":"describe"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,aW1hZ2U="}}
            ])
        );
        // plain text users keep a string content
        let plain = OpenAiDriver::map_messages(&[json!({"role":"user","content":"hi"})]);
        assert_eq!(plain[0]["content"], json!("hi"));
    }

    #[tokio::test]
    async fn azure_uses_deployment_path_api_version_and_api_key_header() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n",
            "\n",
            "data: [DONE]\n",
            "\n",
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = OpenAiDriver::new_azure(
            format!("{base}/openai/v1"),
            "az-key".into(),
            "gpt-4o".into(),
            "dep-gpt".into(),
            "2024-10-21".into(),
        );
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.text.as_deref(), Some("ok"));
        let recorded = rx.recv().await.unwrap();
        let first_line = recorded.lines().next().unwrap_or_default().to_string();
        assert!(
            first_line
                .contains("/openai/v1/deployments/dep-gpt/chat/completions?api-version=2024-10-21"),
            "{}",
            first_line
        );
        let lower = recorded.to_lowercase();
        assert!(lower.contains("api-key: az-key"), "{recorded}");
        assert!(
            !lower.contains("authorization"),
            "azure must not send bearer: {recorded}"
        );
    }

    // ── E5S13: compat flag fixtures (the mock proxy records the request) ──

    /// A minimal echo SSE stream.
    const ECHO: &str = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"echo\"}}]}\n\ndata: [DONE]\n\n";

    /// Split a recorded request into (lowercased header lines, body JSON).
    fn split_request(recorded: &str) -> (Vec<String>, Value) {
        let (head, body) = recorded.split_once("\n---\n").unwrap();
        let mut lines = head.lines();
        lines.next(); // the request line
        let headers: Vec<String> = lines.map(|l| l.trim().to_lowercase()).collect();
        let body: Value = serde_json::from_str(body).unwrap();
        (headers, body)
    }

    fn reasoning_meta() -> super::super::ThinkingMeta {
        super::super::ThinkingMeta {
            reasoning: true,
            level_map: Some(json!({"off": "none", "low": "low", "high": "high"})),
            max_tokens: None,
        }
    }

    /// `thinkingFormat: zai` — `thinking: {type, clear_thinking}` + the
    /// mapped effort (upstream buildParams zai branch).
    #[tokio::test]
    async fn e5s13_thinking_format_zai() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat = serde_json::from_value(json!({"thinkingFormat": "zai"})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_thinking(reasoning_meta(), Some("high".into()))
            .with_compat(compat);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "clear_thinking": false})
        );
        assert_eq!(body["reasoning_effort"], json!("high"));
        assert!(body.get("reasoning_effort").is_some());
    }

    /// `thinkingFormat: qwen` — top-level `enable_thinking` + effort.
    #[tokio::test]
    async fn e5s13_thinking_format_qwen() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat = serde_json::from_value(json!({"thinkingFormat": "qwen"})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_thinking(reasoning_meta(), Some("high".into()))
            .with_compat(compat);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(body["enable_thinking"], json!(true));
        assert_eq!(body["reasoning_effort"], json!("high"));
        assert!(body.get("reasoning").is_none());
    }

    /// `thinkingFormat: deepseek` — `thinking: {type: enabled}` + effort.
    #[tokio::test]
    async fn e5s13_thinking_format_deepseek() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat = serde_json::from_value(json!({"thinkingFormat": "deepseek"})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_thinking(reasoning_meta(), Some("high".into()))
            .with_compat(compat);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(body["thinking"], json!({"type": "enabled"}));
        assert_eq!(body["reasoning_effort"], json!("high"));
    }

    /// `thinkingFormat: openrouter` — nested `reasoning: {effort}`.
    #[tokio::test]
    async fn e5s13_thinking_format_openrouter() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"thinkingFormat": "openrouter"})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_thinking(reasoning_meta(), Some("high".into()))
            .with_compat(compat);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert!(body.get("reasoning_effort").is_none());
    }

    /// Mid-convo system messages: the flag false (default) collapses the
    /// later system message into the leading one; true keeps both.
    #[tokio::test]
    async fn e5s13_mid_convo_system_collapse() {
        let convo = vec![
            json!({"role":"system","content":"HEAD"}),
            json!({"role":"user","content":"u1"}),
            json!({"role":"system","content":"MID"}),
        ];
        // default (flag false): one folded system message.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into());
        d.complete(&convo, Box::new(|_| {})).await.unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        let sys: Vec<&Value> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "system")
            .collect();
        assert_eq!(sys.len(), 1, "collapsed to the leading system message");
        assert_eq!(sys[0]["content"], json!("HEAD\n\nMID"));
        // flag true: both stay in place.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"supportsMidConvoSystemMessages": true})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.complete(&convo, Box::new(|_| {})).await.unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        let sys: Vec<&Value> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "system")
            .collect();
        assert_eq!(sys.len(), 2);
        assert_eq!(sys[1]["content"], json!("MID"));
    }

    /// `cacheControlFormat: "anthropic"` — cache_control markers on the
    /// system message, the last tool and the last conversation message;
    /// `cacheWarming: "off"` strips them.
    #[tokio::test]
    async fn e5s13_cache_control_anthropic_format() {
        let compat: Compat =
            serde_json::from_value(json!({"cacheControlFormat": "anthropic"})).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_compat(compat.clone())
            .with_cache(true, false);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        let cc = json!({"type": "ephemeral"});
        // system: string content became a marked block.
        assert_eq!(body["messages"][0]["content"][0]["cache_control"], cc);
        // last tool carries the marker.
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.last().unwrap()["cache_control"], cc);
        // last conversation message (toolResult -> role tool) carries it.
        let last = body["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["content"][0]["cache_control"], cc);
        // cacheWarming off: no markers anywhere.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_compat(compat)
            .with_cache(false, false);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert!(!body.to_string().contains("cache_control"));
    }

    /// Long retention adds the `1h` ttl to the markers.
    #[tokio::test]
    async fn e5s13_cache_control_long_retention_ttl() {
        let compat: Compat = serde_json::from_value(
            json!({"cacheControlFormat": "anthropic", "supportsLongCacheRetention": true}),
        )
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_compat(compat)
            .with_cache(true, true);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    /// Session-affinity headers from the session id (openai + openrouter
    /// formats; the flag off sends none).
    #[tokio::test]
    async fn e5s13_session_affinity_headers() {
        // default auto-detection on a non-openrouter base: openai format.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"sendSessionAffinityHeaders": true})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.set_session_id(Some("sess-42"));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (headers, _) = split_request(&rx.recv().await.unwrap());
        assert!(
            headers.contains(&"session_id: sess-42".to_string()),
            "{headers:?}"
        );
        assert!(headers.contains(&"x-client-request-id: sess-42".to_string()));
        assert!(headers.contains(&"x-session-affinity: sess-42".to_string()));
        // openrouter format: x-session-id only.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat = serde_json::from_value(
            json!({"sendSessionAffinityHeaders": true, "sessionAffinityFormat": "openrouter"}),
        )
        .unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.set_session_id(Some("sess-42"));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (headers, _) = split_request(&rx.recv().await.unwrap());
        assert!(
            headers.contains(&"x-session-id: sess-42".to_string()),
            "{headers:?}"
        );
        assert!(!headers.iter().any(|h| h.starts_with("session_id:")));
        // no session id set: no affinity headers.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"sendSessionAffinityHeaders": true})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (headers, _) = split_request(&rx.recv().await.unwrap());
        assert!(!headers.iter().any(|h| h.contains("session")));
    }

    /// prompt-cache key/retention: `enabled` sends the clamped session id,
    /// `disabled` never, long retention adds `prompt_cache_retention`.
    #[tokio::test]
    async fn e5s13_prompt_cache_key_modes() {
        // enabled + session id -> the key.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"promptCacheKeyMode": "enabled"})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.set_session_id(Some("sess-7"));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(body["prompt_cache_key"], json!("sess-7"));
        // disabled -> never.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"promptCacheKeyMode": "disabled"})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.set_session_id(Some("sess-7"));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert!(body.get("prompt_cache_key").is_none());
        // long retention -> prompt_cache_retention "24h" (auto mode sends
        // the key with long retention when supported).
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"supportsLongCacheRetention": true})).unwrap();
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_compat(compat)
            .with_cache(true, true);
        d.set_session_id(Some("sess-7"));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(body["prompt_cache_retention"], json!("24h"));
        assert_eq!(body["prompt_cache_key"], json!("sess-7"));
    }

    /// The E4S2 stream field: the model's `samplingParams` (temperature)
    /// merges into the request body (upstream Object.assign, last).
    #[tokio::test]
    async fn e5s13_sampling_params_temperature() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_sampling_params(Some(json!({"temperature": 0.7, "top_p": 0.9})));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(body["temperature"], json!(0.7));
        assert_eq!(body["top_p"], json!(0.9));
    }

    /// E5S7 bug round 1 (LOW 4) regression: the map's "off" entry applies
    /// at the DEFAULT level (driver slot `None` — a default run never calls
    /// `set_thinking_level`): upstream's default level is "off", so the two
    /// spellings of off must not diverge. An explicit `Some("off")` gives
    /// the same body; a non-off level does NOT pick up the off entry.
    #[tokio::test]
    async fn e5s7_sampling_params_by_level_off_applies_at_default_level() {
        let by_level = json!({
            "off": {"temperature": 0.42},
            "high": {"temperature": 0.9}
        });
        // Default run: the slot is None — the "off" entry rides anyway.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_sampling_params(Some(json!({"temperature": 0.7})))
            .with_sampling_params_by_thinking_level(Some(by_level.clone()));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(body["temperature"], json!(0.42));
        // Explicit Some("off") — the same body (no divergence).
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_thinking(super::super::ThinkingMeta::default(), Some("off".into()))
            .with_sampling_params(Some(json!({"temperature": 0.7})))
            .with_sampling_params_by_thinking_level(Some(by_level.clone()));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(body["temperature"], json!(0.42));
        // A non-off level keeps its own entry — the off entry does not leak.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(ECHO), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "m".into())
            .with_thinking(super::super::ThinkingMeta::default(), Some("high".into()))
            .with_sampling_params(Some(json!({"temperature": 0.7})))
            .with_sampling_params_by_thinking_level(Some(by_level));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(body["temperature"], json!(0.9));
    }

    /// E5S2: `reasoning_content` deltas stream to the thinking block, not
    /// the answer text.
    #[tokio::test]
    async fn e5s2_reasoning_content_streams_to_thinking() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm \"}}]}\n\n",
            "data: [DONE]\\n\\n",
        );
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = OpenAiDriver::new(base, "k".into(), "gpt-5".into());
        let mut events: Vec<String> = Vec::new();
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|ev: crate::model::StreamDelta| {
                    events.push(format!("{ev:?}"));
                }),
            )
            .await
            .unwrap();
        assert_eq!(turn.thinking.as_deref(), Some("hmm "));
        assert_eq!(turn.text, None);
        assert!(events.iter().any(|e| e.contains("ThinkingDelta")));
        assert!(events.iter().any(|e| e.contains("ThinkingEnd")));
    }
}
