//! Mistral `conversations` wire driver (streaming, tool calls).
//! Endpoint shape per upstream `packages/ai/src/api/mistral-conversations.ts`
//! (pinned 64a15f4): `POST {base}/v1/chat/completions`, an
//! OpenAI-completions-compatible body whose assistant tool calls carry the
//! Mistral 9-char alphanumeric `id` form (upstream normalizer + `shortHash`
//! port), and SSE chunks whose `delta.content` is a string or an array of
//! `{type: "text"|"thinking"}` content chunks.
//! The base URL is the catalog's provider base (`https://api.mistral.ai`;
//! the driver appends `/v1/chat/completions`).
use crate::model::{AssistantTurn, ModelDriver, StreamDelta, ToolCallSpec, Usage};
use crate::provider::compat::{self, Compat};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;

/// Upstream `MISTRAL_TOOL_CALL_ID_LENGTH`.
const MISTRAL_TOOL_CALL_ID_LENGTH: usize = 9;

#[derive(Debug)]
pub struct MistralDriver {
    base_url: String,
    api_key: String,
    model: String,
    client: reqwest::Client,
    /// E5S2: thinking metadata (catalog) + the active thinking level
    /// (shared slot — the driver is an `Arc`, swapped per model).
    pub meta: super::ThinkingMeta,
    pub thinking: std::sync::Arc<std::sync::RwLock<Option<String>>>,
    /// E5S13: the resolved compat surface (catalog + models.json).
    compat: Compat,
    /// E5S13: the retry policy (settings `retry.*`).
    retry: super::RetryPolicy,
    /// E5S7: the models.json header chain (resolved values); an explicit
    /// `authorization` entry replaces the driver's default bearer.
    extra_headers: std::collections::BTreeMap<String, String>,
}

impl MistralDriver {
    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        Self {
            base_url,
            api_key,
            model,
            client: reqwest::Client::new(),
            meta: super::ThinkingMeta::default(),
            thinking: std::sync::Arc::new(std::sync::RwLock::new(None)),
            compat: Compat::default(),
            retry: super::RetryPolicy::default(),
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    /// E5S7: the models.json header chain (resolved values ride the
    /// request; an explicit `authorization` entry replaces the bearer).
    pub fn with_headers(mut self, headers: std::collections::BTreeMap<String, String>) -> Self {
        self.extra_headers = headers;
        self
    }

    /// E5S2: attach the catalog thinking metadata + the current level.
    pub fn with_thinking(mut self, meta: super::ThinkingMeta, level: Option<String>) -> Self {
        self.meta = meta;
        self.thinking = std::sync::Arc::new(std::sync::RwLock::new(level));
        self
    }

    /// E5S13: the resolved compat surface (called from `build_provider`).
    pub fn with_compat(mut self, compat: Compat) -> Self {
        self.compat = compat;
        self
    }

    /// E5S13: the retry policy (settings `retry.*`; called from
    /// `build_provider`).
    pub fn with_retry(mut self, retry: super::RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// The driver's base URL (read by the in-crate dispatch table test,
    /// which pins it against the catalog snapshot).
    #[allow(dead_code)]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// E5S2: set the active thinking level (shared slot; `None` = off).
    pub fn set_thinking_level(&self, level: Option<&str>) {
        *self.thinking.write().unwrap() = level.map(str::to_string);
    }

    /// pi-format conversation -> Mistral chat messages. Assistant tool-call
    /// ids are normalized to the Mistral 9-char alphanumeric form (upstream
    /// `createMistralToolCallIdNormalizer`: stable per id, collision-retried).
    fn map_messages(convo: &[Value]) -> Vec<Value> {
        let mut id_map: HashMap<String, String> = HashMap::new();
        let mut reverse: HashMap<String, String> = HashMap::new();
        let mut normalize = |id: &str| {
            if let Some(existing) = id_map.get(id) {
                return existing.clone();
            }
            let mut attempt = 0u32;
            loop {
                let candidate = derive_mistral_tool_call_id(id, attempt);
                let owner = reverse.get(&candidate);
                if owner.is_none() || owner.map(String::as_str) == Some(id) {
                    reverse.insert(candidate.clone(), id.to_string());
                    id_map.insert(id.to_string(), candidate.clone());
                    return candidate;
                }
                attempt += 1;
            }
        };
        let mut out = Vec::new();
        for m in convo {
            match m.get("role").and_then(Value::as_str) {
                Some("system") => {
                    if let Some(c) = m.get("content").and_then(Value::as_str) {
                        out.push(json!({"role":"system","content":c}));
                    }
                }
                Some("user") => {
                    // Images: pi-ai image blocks -> Mistral `image_url`
                    // data-URL parts (the OpenAI-compat chunk shape); text
                    // stays a string when there are no images.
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
                    let mut tool_calls: Vec<Value> = Vec::new();
                    if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                        for b in blocks {
                            match b.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    let t =
                                        b.get("text").and_then(Value::as_str).unwrap_or_default();
                                    if !text.is_empty() {
                                        text.push(' ');
                                    }
                                    text.push_str(t);
                                }
                                Some("toolCall") => {
                                    let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                                    tool_calls.push(json!({
                                        "id": normalize(id),
                                        "type": "function",
                                        "function": {
                                            "name": b.get("name").cloned().unwrap_or(Value::Null),
                                            "arguments": b.get("input").or_else(|| b.get("arguments")).map(|v| v.to_string()).unwrap_or_default(),
                                        },
                                        "index": tool_calls.len(),
                                    }));
                                }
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
                Some("toolResult") => {
                    let id = m.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": normalize(id),
                        "content": Self::text_of(m.get("content")),
                    }));
                }
                _ => {} // custom/unknown roles are skipped in v0
            }
        }
        out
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

    /// The system message's `toolsAdded` -> Mistral function tools
    /// (`strict: false` — the catalog carries no per-model strict flag;
    /// Mistral Large 4 strict-mode silence is upstream #12148 territory).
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
                            "strict": false,
                        },
                    })
                })
            })
            .collect()
    }

    async fn complete_impl<'a>(
        &'a self,
        convo: &'a [Value],
        mut on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Result<AssistantTurn> {
        // E5S13: mid-convo system messages — the flag false (default)
        // collapses later system messages into the leading one.
        let collapsed;
        let convo: &[Value] = if self.compat.mid_convo_system_messages() {
            convo
        } else {
            collapsed = compat::collapse_system_messages(convo);
            &collapsed
        };
        let tools = Self::tools_from(convo);
        let mut body =
            json!({"model":self.model,"stream":true,"messages":Self::map_messages(convo)});
        // E5S2: Mistral thinking wire (upstream `streamSimple`: models with
        // a thinkingLevelMap send `reasoning_effort`; other reasoning
        // models send `prompt_mode: "reasoning"`).
        let level = self.thinking.read().unwrap().clone();
        if let Some(fields) = super::mistral_thinking_fields(&self.meta, level.as_deref()) {
            for (k, v) in fields {
                body[k] = v;
            }
        }
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }
        let url = format!(
            "{}/v1/chat/completions",
            self.base_url.trim_end_matches('/')
        );
        let resp = super::send_with_retry_with(
            || {
                let req = self.client.post(&url).json(&body);
                // E5S7: an explicit `authorization` header (authHeader)
                // replaces the default bearer instead of duplicating it.
                let req = if super::has_explicit_authorization(&self.extra_headers) {
                    req
                } else {
                    req.bearer_auth(&self.api_key)
                };
                super::apply_extra_headers(req, &self.extra_headers)
            },
            &self.retry,
        )
        .await
        .map_err(|f| anyhow::anyhow!("{}", f.message("mistral")))?;
        let mut text = String::new();
        let mut text_started = false;
        let mut thinking = String::new(); // E5S2
        let mut usage = Usage::default();
        let mut finish_reason: Option<String> = None;
        // index -> (id, name, accumulated argument JSON string)
        let mut calls: BTreeMap<u32, (String, String, String)> = BTreeMap::new();
        let mut buf = String::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("mistral stream error")?;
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
                    bail!("mistral stream error: {err}");
                }
                if let Some(u) = v.get("usage") {
                    let prompt = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let cached = u
                        .pointer("/prompt_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                        .or_else(|| u.get("num_cached_tokens").and_then(Value::as_u64))
                        .unwrap_or(0);
                    usage.input = prompt.saturating_sub(cached);
                    usage.output = u
                        .get("completion_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    usage.cache_read = cached;
                }
                let Some(choice) = v.pointer("/choices/0") else {
                    continue;
                };
                if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
                    if !fr.is_empty() {
                        finish_reason = Some(fr.to_string());
                    }
                }
                let Some(delta) = choice.get("delta") else {
                    continue;
                };
                // `delta.content` is a string or an array of
                // {type: "text"|"thinking"} chunks (upstream MistralContentChunk).
                if let Some(content) = delta.get("content") {
                    match content {
                        Value::String(t) => {
                            if t.is_empty() {
                                continue; // GLM-on-Mistral empty deltas (upstream)
                            }
                            if !text_started {
                                text_started = true;
                                on_delta(StreamDelta::TextStart { index: 0 });
                            }
                            text.push_str(t);
                            on_delta(StreamDelta::TextDelta {
                                index: 0,
                                delta: t.clone(),
                            });
                        }
                        Value::Array(chunks) => {
                            for c in chunks {
                                match c.get("type").and_then(Value::as_str) {
                                    Some("thinking") => {
                                        let t = c
                                            .get("thinking")
                                            .and_then(Value::as_array)
                                            .map(|parts| {
                                                parts
                                                    .iter()
                                                    .filter_map(|p| {
                                                        p.get("text").and_then(Value::as_str)
                                                    })
                                                    .collect::<String>()
                                            })
                                            .unwrap_or_default();
                                        if t.is_empty() {
                                            continue;
                                        }
                                        thinking.push_str(&t);
                                        on_delta(StreamDelta::ThinkingDelta { delta: t });
                                    }
                                    Some("text") => {
                                        let t = c.get("text").and_then(Value::as_str).unwrap_or("");
                                        if t.is_empty() {
                                            continue;
                                        }
                                        if !text_started {
                                            text_started = true;
                                            on_delta(StreamDelta::TextStart { index: 0 });
                                        }
                                        text.push_str(t);
                                        on_delta(StreamDelta::TextDelta {
                                            index: 0,
                                            delta: t.to_string(),
                                        });
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(items) = delta.get("tool_calls").and_then(Value::as_array) {
                    for c in items {
                        let idx = c.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let e = calls.entry(idx).or_default();
                        let (had_id, had_name) = (!e.0.is_empty(), !e.1.is_empty());
                        if let Some(id) = c.get("id").and_then(Value::as_str) {
                            if id != "null" {
                                e.0 = id.to_string();
                            }
                        }
                        if let Some(n) = c.pointer("/function/name").and_then(Value::as_str) {
                            e.1 = n.to_string();
                        }
                        // arguments is a string fragment or a JSON object
                        // (upstream JSON.stringifies the object form).
                        let fragment = match c.pointer("/function/arguments") {
                            Some(Value::String(s)) => Some(s.clone()),
                            Some(other) => Some(other.to_string()),
                            None => None,
                        };
                        let first_seen =
                            (!had_id || !had_name) && !e.0.is_empty() && !e.1.is_empty();
                        if first_seen {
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
        match finish_reason.as_deref() {
            Some("stop") | Some("tool_calls") | Some("length") => {}
            Some(other) => bail!("mistral stream finished with unexpected reason: {other}"),
            None => bail!("mistral stream ended without a finish reason"),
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

impl ModelDriver for MistralDriver {
    fn complete<'a>(
        &'a self,
        convo: &'a [Value],
        on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Pin<Box<dyn Future<Output = Result<AssistantTurn>> + Send + 'a>> {
        Box::pin(async move { self.complete_impl(convo, on_delta).await })
    }
}

// ── Upstream tool-call id normalization (mistral-conversations.ts) ─────────

/// Upstream `shortHash` (utils/hash.ts, pinned 64a15f4): the two 32-bit
/// finalizer halves rendered base-36.
fn short_hash(s: &str) -> String {
    let mut h1: u32 = 0xdeadbeef;
    let mut h2: u32 = 0x41c6ce57;
    for unit in s.encode_utf16() {
        let ch = unit as u32;
        h1 = (h1 ^ ch).wrapping_mul(2654435761);
        h2 = (h2 ^ ch).wrapping_mul(1597334677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2246822507) ^ (h2 ^ (h2 >> 13)).wrapping_mul(3266489909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2246822507) ^ (h1 ^ (h1 >> 13)).wrapping_mul(3266489909);
    to_base36(h2) + &to_base36(h1)
}

const BASE36: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

fn to_base36(mut v: u32) -> String {
    if v == 0 {
        return "0".into();
    }
    let mut s = String::new();
    while v > 0 {
        s.insert(0, BASE36[(v % 36) as usize] as char);
        v /= 36;
    }
    s
}

/// Upstream `deriveMistralToolCallId`: alphanumerics kept, else the short
/// hash (alphanumeric, truncated to the 9-char length).
fn derive_mistral_tool_call_id(id: &str, attempt: u32) -> String {
    let normalized: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if attempt == 0 && normalized.len() == MISTRAL_TOOL_CALL_ID_LENGTH {
        return normalized;
    }
    let seed_base = if normalized.is_empty() {
        id.to_string()
    } else {
        normalized
    };
    let seed = if attempt == 0 {
        seed_base
    } else {
        format!("{seed_base}:{attempt}")
    };
    short_hash(&seed)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(MISTRAL_TOOL_CALL_ID_LENGTH)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::mock;

    /// The upstream reference vectors: an id that is already 9
    /// alphanumerics is kept as-is; everything else derives the 9-char
    /// alphanumeric hash form.
    #[test]
    fn tool_call_id_normalization_matches_upstream_shape() {
        assert_eq!(derive_mistral_tool_call_id("abc123456", 0), "abc123456");
        let d = derive_mistral_tool_call_id("tc_9", 0);
        assert_eq!(d.len(), 9, "{d}");
        assert!(d.chars().all(|c| c.is_ascii_alphanumeric()), "{d}");
        // Deterministic per id (stable across the normalizer's attempts).
        assert_eq!(d, derive_mistral_tool_call_id("tc_9", 0));
        let empty = derive_mistral_tool_call_id("", 0);
        assert_eq!(empty.len(), 9);
    }

    #[test]
    fn maps_conversation_tools_and_assistant_calls() {
        let convo = mock::test_convo();
        let msgs = MistralDriver::map_messages(&convo);
        assert_eq!(msgs[0], json!({"role":"system","content":"SYS PROMPT"}));
        assert_eq!(msgs[1]["content"], "do it");
        // Assistant: text + the normalized 9-char tool-call id, args as a
        // JSON string, the `index` field.
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "calling");
        let tc = &msgs[2]["tool_calls"][0];
        assert_eq!(tc["type"], "function");
        assert_eq!(tc["function"]["name"], "bash");
        assert_eq!(tc["function"]["arguments"], "{\"command\":\"ls\"}");
        assert_eq!(tc["index"], 0);
        let id = tc["id"].as_str().unwrap();
        assert_eq!(id.len(), 9, "normalized id: {id}");
        // toolResult carries the SAME normalized id as the assistant call.
        assert_eq!(msgs[3]["tool_call_id"], id);
        assert_eq!(msgs[3]["content"], "file.txt");
    }

    #[test]
    fn tools_carry_strict_false() {
        let convo = vec![json!({"role":"system","content":"s","toolsAdded":[
            {"name":"bash","description":"run","parameters":{"type":"object"}}
        ]})];
        assert_eq!(
            MistralDriver::tools_from(&convo),
            vec![json!({"type":"function","function":{
                "name":"bash","description":"run",
                "parameters":{"type":"object"},"strict":false
            }})]
        );
    }

    #[tokio::test]
    async fn streams_text_tool_calls_and_thinking_chunks() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"text\":\"hmm \"}]}]}}]}\n",
            "\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n",
            "\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"toolcall1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\"}}]}}]}\n",
            "\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"ls\\\"}\"}}]}}]}\n",
            "\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4,\"prompt_tokens_details\":{\"cached_tokens\":2}}}\n",
            "\n",
            "data: [DONE]\n",
            "\n",
        );
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = MistralDriver::new(base, "k".into(), "ministral-8b-latest".into());
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.text.as_deref(), Some("Hel"));
        assert_eq!(turn.thinking.as_deref(), Some("hmm "));
        assert_eq!(
            turn.tool_calls,
            vec![ToolCallSpec {
                id: "toolcall1".into(),
                name: "bash".into(),
                input: json!({"command":"ls"})
            }]
        );
        assert_eq!(turn.usage.input, 8); // 10 - 2 cached
        assert_eq!(turn.usage.output, 4);
        assert_eq!(turn.usage.cache_read, 2);
        // The request: the /v1/chat/completions path under the provider base,
        // bearer auth, the 9-char normalized assistant tool-call id.
        let rec = rx.recv().await.unwrap();
        let first = rec.lines().next().unwrap_or_default().to_string();
        assert!(first.contains("/v1/chat/completions"), "{first}");
        assert!(
            rec.to_lowercase().contains("authorization: bearer k"),
            "{rec}"
        );
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(body["model"], "ministral-8b-latest");
        assert_eq!(body["stream"], true);
        let tc = &body["messages"][2]["tool_calls"][0];
        assert_eq!(tc["id"].as_str().unwrap().len(), 9);
        assert!(
            body.get("stream_options").is_none(),
            "no stream_options: {body}"
        );
    }

    #[tokio::test]
    async fn missing_finish_reason_is_typed() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\ndata: [DONE]\n\n";
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = MistralDriver::new(base, "k".into(), "m".into());
        let err = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("without a finish reason"), "{err}");
    }
}
