//! Anthropic native `messages` driver (streaming, tool use).
//! `x-api-key` + `anthropic-version` headers; `system` as top-level field;
//! `toolResult` maps to user-role `tool_result` blocks; consecutive same-role
//! messages are merged (the API requires strict alternation).
use crate::model::{AssistantTurn, ModelDriver, StreamDelta, ToolCallSpec};
use crate::provider::compat::{self, Compat};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 4096;

#[derive(Debug)]
pub struct AnthropicDriver {
    base_url: String,
    api_key: String,
    model: String,
    client: reqwest::Client,
    /// E5S2: thinking metadata (catalog) + the active thinking level.
    pub meta: super::ThinkingMeta,
    pub thinking: Arc<RwLock<Option<String>>>,
    /// E5S13: the resolved compat surface (catalog + models.json).
    compat: Compat,
    /// E5S13: the retry policy (settings `retry.*`).
    retry: super::RetryPolicy,
    /// E5S13: `(cache active, long retention)` — `cacheWarming` + `PI_CACHE_RETENTION`.
    cache: (bool, bool),
    /// E5S13: the session id (session-affinity headers).
    session_id: Arc<RwLock<Option<String>>>,
    /// E5S7: the models.json header chain (resolved values); the default
    /// `x-api-key` auth stays — an explicit `authorization` entry (authHeader)
    /// rides alongside (upstream sends both).
    extra_headers: std::collections::BTreeMap<String, String>,
}

impl AnthropicDriver {
    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        Self {
            base_url,
            api_key,
            model,
            client: reqwest::Client::new(),
            meta: super::ThinkingMeta::default(),
            thinking: Arc::new(RwLock::new(None)),
            compat: Compat::default(),
            retry: super::RetryPolicy::default(),
            cache: (true, false),
            session_id: Arc::new(RwLock::new(None)),
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    /// E5S7: the models.json header chain (resolved values ride the
    /// request alongside the wire's own auth headers).
    pub fn with_headers(mut self, headers: std::collections::BTreeMap<String, String>) -> Self {
        self.extra_headers = headers;
        self
    }

    /// E5S2: attach the catalog thinking metadata + the current level.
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

    /// E5S13: the session id (session-affinity headers).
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

    /// Maps the pi-format conversation to Anthropic messages with strict
    /// user/assistant alternation (consecutive same-role entries are merged).
    /// E5S13: with `mid_convo` (the `supportsMidConvoSystemMessages` flag),
    /// system messages after the first stay as system-role messages inside
    /// the conversation; without it they fold into the top-level `system`
    /// (the caller collapses them — `collapse_system_messages`).
    fn map_messages(convo: &[Value], mid_convo: bool) -> Vec<Value> {
        let mut seen_system = false;
        let mut out: Vec<Value> = Vec::new();
        for m in convo {
            let (role, content) = match m.get("role").and_then(Value::as_str) {
                Some("user") => {
                    let mut blocks: Vec<Value> =
                        vec![json!({"type":"text","text":Self::text_of(m.get("content"))})];
                    // S8: pi-ai image blocks -> Anthropic base64 image sources.
                    if let Some(src) = m.get("content").and_then(Value::as_array) {
                        for b in src
                            .iter()
                            .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                        {
                            if let Some(data) = b.get("data").and_then(Value::as_str) {
                                let mime = b
                                    .get("mimeType")
                                    .and_then(Value::as_str)
                                    .unwrap_or("image/png");
                                blocks.push(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}));
                            }
                        }
                    }
                    ("user", json!(blocks))
                }
                Some("assistant") => {
                    let mut blocks = Vec::new();
                    if let Some(src) = m.get("content").and_then(Value::as_array) {
                        for b in src {
                            match b.get("type").and_then(Value::as_str) {
								Some("text") => blocks.push(json!({"type":"text","text":b.get("text").cloned().unwrap_or(Value::Null)})),
								Some("toolCall") => blocks.push(json!({
									"type": "tool_use",
									"id": b.get("id").cloned().unwrap_or(Value::Null),
									"name": b.get("name").cloned().unwrap_or(Value::Null),
									"input": b.get("input").or_else(|| b.get("arguments")).cloned().unwrap_or(json!({})),
								})),
								_ => {}
							}
                        }
                    }
                    ("assistant", json!(blocks))
                }
                Some("toolResult") => (
                    "user",
                    json!([{
                        "type": "tool_result",
                        "tool_use_id": m.get("toolCallId").cloned().unwrap_or(Value::Null),
                        "content": Self::text_of(m.get("content")),
                        "is_error": m.get("isError").and_then(Value::as_bool).unwrap_or(false),
                    }]),
                ),
                Some("system") => {
                    // The first system message feeds the top-level `system`
                    // field; later ones stay in-conversation only when the
                    // model accepts them (E5S13 compat flag).
                    if !seen_system {
                        seen_system = true;
                        continue;
                    }
                    if mid_convo {
                        (
                            "system",
                            json!([{"type":"text","text":Self::text_of(m.get("content"))}]),
                        )
                    } else {
                        continue;
                    }
                }
                _ => continue,
            };
            let msg = json!({"role": role, "content": content});
            if out.last().is_some_and(|p| p["role"] == msg["role"]) {
                // merge: concatenate block arrays
                let merged = out.last_mut().unwrap()["content"]
                    .as_array_mut()
                    .unwrap()
                    .drain(..)
                    .chain(msg["content"].as_array().unwrap().iter().cloned())
                    .collect::<Vec<_>>();
                out.last_mut().unwrap()["content"] = json!(merged);
            } else {
                out.push(msg);
            }
        }
        out
    }

    /// E5S13: the top-level `system` text. With the mid-convo flag false
    /// (default) every system message's text folds in (upstream
    /// `getCurrentSystemMessage`, joined with "\n\n"); with the flag true
    /// only the first system message leads (later ones ride the
    /// conversation as system-role messages).
    fn system_from(convo: &[Value], mid_convo: bool) -> Option<String> {
        if mid_convo {
            return convo
                .iter()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("system"))
                .and_then(|m| m.get("content").and_then(Value::as_str))
                .map(str::to_string);
        }
        let texts: Vec<String> = convo
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("system"))
            .filter_map(|m| m.get("content").and_then(Value::as_str))
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        (!texts.is_empty()).then(|| texts.join("\n\n"))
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
						"name": name,
						"description": d.get("description").cloned().unwrap_or(Value::Null),
						"input_schema": d.get("parameters").cloned().unwrap_or(json!({"type":"object"})),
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
        // E5S13: mid-convo system messages — the flag false (default) folds
        // later system messages into the top-level `system`; true keeps them
        // as system-role messages inside the conversation.
        let mid_convo = self.compat.mid_convo_system_messages();
        let collapsed;
        let convo: &[Value] = if mid_convo {
            convo
        } else {
            collapsed = compat::collapse_system_messages(convo);
            &collapsed
        };
        let mut messages = Self::map_messages(convo, mid_convo);
        let mut body = json!({
            "model": self.model,
            "max_tokens": DEFAULT_MAX_TOKENS,
            "stream": true,
            "messages": Value::Null, // messages ride in below (cache markers first)
        });
        // E5S2 + E5S13: extended thinking — budget-based by default; the
        // `forceAdaptiveThinking` compat flag selects the upstream adaptive
        // format (`thinking.type: adaptive` + `output_config.effort`, no
        // budget, no max_tokens adjustment).
        // E5S13 bug round 1: `Some("off")` is the off level on every path
        // (CLI/RPC/TUI) — no thinking block at all (adaptive or budget).
        let level = self.thinking.read().unwrap().clone().filter(|l| l != "off");
        if let Some(l) = level.as_deref() {
            if self.meta.reasoning {
                if self.compat.force_adaptive_thinking.unwrap_or(false) {
                    let effort = super::map_thinking_level_to_effort(&self.meta, l);
                    body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
                    body["output_config"] = json!({"effort": effort});
                } else {
                    let budget = super::thinking_budget(l);
                    let model_max = self
                        .meta
                        .max_tokens
                        .unwrap_or(u64::from(DEFAULT_MAX_TOKENS));
                    let max_t = u64::from(DEFAULT_MAX_TOKENS)
                        .saturating_add(budget)
                        .min(model_max);
                    let budget = if max_t <= budget {
                        std::cmp::min(budget, max_t.saturating_sub(super::MIN_ANSWER_TOKENS))
                    } else {
                        budget
                    };
                    body["max_tokens"] = json!(max_t);
                    body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
                }
            }
        }
        if let Some(sys) = Self::system_from(convo, mid_convo) {
            body["system"] = json!(sys);
        }
        let mut tools = Self::tools_from(convo);
        // E5S13: prompt-cache cache_control markers (upstream
        // `getCacheControl`: ephemeral; long retention adds `ttl: "1h"` —
        // the anthropic wire defaults `supportsLongCacheRetention` to true).
        let cache_active = self.cache.0;
        let long = self.cache.1 && self.compat.long_cache_retention_or(true);
        if cache_active {
            let mut cc = json!({"type": "ephemeral"});
            if long {
                cc["ttl"] = json!("1h");
            }
            if let Some(sys) = body["system"].as_str() {
                let sys = sys.to_string();
                body["system"] = json!([{"type": "text", "text": sys, "cache_control": cc}]);
            }
            if self.compat.supports_cache_control_on_tools.unwrap_or(true) {
                if let Some(last) = tools.last_mut() {
                    last["cache_control"] = cc.clone();
                }
            }
            // The last user/system message: the marker on its last content
            // block (upstream `convertMessages` tail).
            if let Some(last) = messages.last_mut() {
                let role_ok = matches!(
                    last.get("role").and_then(Value::as_str),
                    Some("user") | Some("system")
                );
                let block_ok = last
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|b| b.last())
                    .and_then(|b| b.get("type"))
                    .and_then(Value::as_str)
                    .is_some_and(|t| matches!(t, "text" | "image" | "tool_result"));
                if role_ok && block_ok {
                    last["content"].as_array_mut().unwrap().last_mut().unwrap()["cache_control"] =
                        cc.clone();
                }
            }
        }
        body["messages"] = json!(messages);
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }
        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        // E5S13: session-affinity headers — sent when caching is enabled
        // (upstream: x-session-affinity from the session id; the openrouter
        // format sends x-session-id instead).
        let affinity: Vec<(&'static str, String)> = {
            let openrouter = self.base_url.contains("openrouter");
            let send = self
                .compat
                .send_session_affinity_headers
                .unwrap_or(openrouter);
            if send && cache_active {
                match self.session_id.read().unwrap().clone() {
                    Some(sid)
                        if self.compat.session_affinity_format
                            == Some(compat::SessionAffinityFormat::Openrouter) =>
                    {
                        vec![("x-session-id", sid)]
                    }
                    Some(sid) => vec![("x-session-affinity", sid)],
                    None => Vec::new(),
                }
            } else {
                Vec::new()
            }
        };
        let resp = super::send_with_retry_with(
            || {
                let mut req = self
                    .client
                    .post(&url)
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", ANTHROPIC_VERSION)
                    .json(&body);
                req = super::apply_extra_headers(req, &self.extra_headers);
                for (name, value) in &affinity {
                    req = req.header(*name, value);
                }
                req
            },
            &self.retry,
        )
        .await
        .map_err(|f| anyhow::anyhow!("{}", f.message("anthropic")))?;
        // per content-block index: ("text", text) | ("tool", id, name, partial_json)
        #[derive(Default)]
        struct Block {
            kind: u8, // 0=unknown, 1=text, 2=tool, 3=thinking (E5S2)
            text: String,
            id: String,
            name: String,
            partial: String,
            /// E5S2: accumulated thinking text + signature delta.
            signature: String,
        }
        let mut blocks: BTreeMap<u32, Block> = BTreeMap::new();
        let mut text_started = false;
        let mut thinking = String::new(); // E5S2: concatenated across blocks
        let mut usage = crate::model::Usage::default();
        let mut buf = String::new();
        let mut event = String::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("anthropic stream error")?;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].to_string();
                buf.drain(..=pos);
                let line = line.trim_end_matches('\r').trim();
                if line.is_empty() {
                    event.clear();
                    continue;
                }
                if let Some(e) = line.strip_prefix("event:") {
                    event = e.trim().to_string();
                    continue;
                }
                let Some(payload) = line.strip_prefix("data:") else {
                    continue;
                };
                let payload = payload.trim();
                let Ok(v) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                match event.as_str() {
                    "error" => bail!(
                        "anthropic stream error: {}",
                        v.get("error").cloned().unwrap_or(v)
                    ),
                    "content_block_start" => {
                        let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let cb = v.get("content_block").cloned().unwrap_or(Value::Null);
                        if cb.get("type").and_then(Value::as_str) == Some("tool_use") {
                            let b = blocks.entry(idx).or_default();
                            b.kind = 2;
                            b.id = cb
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            b.name = cb
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                        } else if cb.get("type").and_then(Value::as_str) == Some("thinking") {
                            // E5S2: a signed thinking block starts.
                            let b = blocks.entry(idx).or_default();
                            b.kind = 3;
                        } else {
                            let b = blocks.entry(idx).or_default();
                            b.kind = 1;
                        }
                    }
                    "content_block_delta" => {
                        let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                        let delta = v.get("delta").cloned().unwrap_or(Value::Null);
                        let b = blocks.entry(idx).or_default();
                        match delta.get("type").and_then(Value::as_str) {
                            Some("text_delta") => {
                                let t = delta
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                if !text_started {
                                    text_started = true;
                                    on_delta(StreamDelta::TextStart { index: 0 });
                                }
                                b.text.push_str(t);
                                on_delta(StreamDelta::TextDelta {
                                    index: 0,
                                    delta: t.to_string(),
                                }); // WP-603: TUI renders tokens as they arrive
                            }
                            // E5S2: thinking content streams to the TUI (and
                            // is kept for replay + the transcript).
                            Some("thinking_delta") => {
                                let t = delta
                                    .get("thinking")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                b.text.push_str(t);
                                thinking.push_str(t);
                                on_delta(StreamDelta::ThinkingDelta {
                                    delta: t.to_string(),
                                });
                            }
                            Some("signature_delta") => {
                                b.signature.push_str(
                                    delta
                                        .get("signature")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default(),
                                );
                            }
                            Some("input_json_delta") => b.partial.push_str(
                                delta
                                    .get("partial_json")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default(),
                            ),
                            _ => {}
                        }
                    }
                    "content_block_stop" => {
                        // E5S2: the thinking run finished — hand the full
                        // text + signature to the turn assembly.
                        let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
                        if blocks.get(&idx).is_some_and(|b| b.kind == 3) {
                            let b = &blocks[&idx];
                            on_delta(StreamDelta::ThinkingEnd {
                                content: b.text.clone(),
                                signature: (!b.signature.is_empty()).then(|| b.signature.clone()),
                            });
                        }
                    }
                    "message_start" => {
                        if let Some(u) = v.pointer("/message/usage") {
                            usage.input =
                                u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                            usage.cache_read = u
                                .get("cache_read_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            usage.cache_write = u
                                .get("cache_creation_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                        }
                    }
                    "message_delta" => {
                        usage.output = v
                            .pointer("/usage/output_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                    }
                    _ => {} // message_stop (block stop handled above)
                }
            }
        }
        let mut text = String::new();
        let mut tool_calls = Vec::new();
        // E5S2: the last non-empty signed-thinking signature wins (replay).
        let mut thinking_signature = None;
        for (_, b) in blocks {
            match b.kind {
                1 if !b.text.is_empty() => {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(&b.text);
                }
                2 => {
                    let input = if b.partial.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&b.partial).unwrap_or(json!({}))
                    };
                    tool_calls.push(ToolCallSpec {
                        id: b.id,
                        name: b.name,
                        input,
                    });
                }
                3 if !b.signature.is_empty() => {
                    thinking_signature = Some(b.signature);
                }
                _ => {}
            }
        }
        // WP-802: stream-end events (upstream assistantMessageEvent parity;
        // tool-call deltas are batched at end for non-OpenAI drivers).
        if text_started {
            on_delta(StreamDelta::TextEnd {
                index: 0,
                content: text.clone(),
            });
        }
        for (i, tc) in tool_calls.iter().enumerate() {
            let idx = i as u32;
            on_delta(StreamDelta::ToolCallStart {
                index: idx,
                id: tc.id.clone(),
                name: tc.name.clone(),
                initial_args: Value::Null,
            });
            on_delta(StreamDelta::ToolCallEnd {
                index: idx,
                tool_call: json!({"id":tc.id,"name":tc.name,"arguments":tc.input.clone()}),
            });
        }
        Ok(AssistantTurn {
            text: if text.is_empty() { None } else { Some(text) },
            tool_calls,
            usage,
            thinking: (!thinking.is_empty()).then(|| thinking.clone()),
            thinking_signature,
        })
    }
}

impl ModelDriver for AnthropicDriver {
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

    #[test]
    fn user_image_becomes_base64_source() {
        let convo = vec![json!({"role":"user","content":[
            {"type":"text","text":"describe"},
            {"type":"image","mimeType":"image/jpeg","data":"aW1hZ2U="}
        ]})];
        let msgs = AnthropicDriver::map_messages(&convo, false);
        let user = &msgs[0];
        assert_eq!(user["role"], "user");
        let blocks = user["content"].as_array().unwrap();
        assert_eq!(blocks[0], json!({"type":"text","text":"describe"}));
        assert_eq!(
            blocks[1],
            json!({"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"aW1hZ2U="}})
        );
    }

    #[tokio::test]
    async fn captures_usage_from_start_and_delta() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sse = concat!(
			"event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":42,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":2}}}\n\n",
			"event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n",
			"event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"yo\"}}\n\n",
			"event: content_block_stop\ndata: {\"index\":0}\n\n",
			"event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":9}}\n\n",
		);
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = AnthropicDriver::new(base, "k".into(), "m".into());
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.usage.input, 42);
        assert_eq!(turn.usage.output, 9);
        assert_eq!(turn.usage.cache_read, 5);
        assert_eq!(turn.usage.cache_write, 2);
    }

    #[tokio::test]
    async fn maps_request_headers_and_shape() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sse = "event: message_stop\ndata: {}\n\n";
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d: Box<dyn ModelDriver> = Box::new(AnthropicDriver::new(
            base,
            "key-1".into(),
            "claude-test".into(),
        ));
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.text, None);
        let req = rx.recv().await.unwrap();
        let lines: Vec<&str> = req.lines().collect();
        let sep = lines.iter().position(|l| *l == "---").unwrap();
        let headers = &lines[1..sep];
        let body: Value = serde_json::from_str(&lines[sep + 1..].join("\n")).unwrap();
        assert_eq!(lines[0], "POST /v1/messages");
        assert!(headers.contains(&"x-api-key: key-1"), "{headers:?}");
        assert!(
            headers.contains(&"anthropic-version: 2023-06-01"),
            "{headers:?}"
        );
        assert_eq!(body["model"], "claude-test");
        assert_eq!(body["stream"], true);
        // E5S13: the anthropic wire carries prompt-cache cache_control
        // markers by default (upstream `getCacheControl` — caching is on
        // unless `cacheWarming: "off"`): the system text becomes a block
        // carrying the marker.
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "SYS PROMPT", "cache_control": {"type": "ephemeral"}}])
        );
        let msgs = body["messages"].as_array().unwrap();
        // user, assistant(tool_use), toolResult->user(tool_result) — alternation kept
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"][0]["text"], "do it");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"][0]["type"], "text");
        assert_eq!(msgs[1]["content"][1]["type"], "tool_use");
        assert_eq!(msgs[1]["content"][1]["name"], "bash");
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "tc_9");
        assert_eq!(body["tools"][0]["name"], "bash");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        // E5S13: the marker also rides the last tool definition and the
        // last conversation message's last content block.
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        let last_blocks = body["messages"][2]["content"].as_array().unwrap();
        assert_eq!(
            last_blocks.last().unwrap()["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[tokio::test]
    async fn assembles_text_blocks_and_tool_use() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sse = concat!(
			"event: message_start\ndata: {\"message\":{\"id\":\"m1\"}}\n\n",
			"event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n",
			"event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Pi \"}}\n\n",
			"event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"rocks\"}}\n\n",
			"event: content_block_stop\ndata: {\"index\":0}\n\n",
			"event: content_block_start\ndata: {\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"hello\"}}\n\n",
			"event: content_block_delta\ndata: {\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"na\"}}\n\n",
			"event: content_block_delta\ndata: {\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"me\\\":\\\"X\\\"}\"}}\n\n",
			"event: content_block_stop\ndata: {\"index\":1}\n\n",
			"event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
			"event: message_stop\ndata: {}\n\n",
		);
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = AnthropicDriver::new(base, "k".into(), "m".into());
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.text.as_deref(), Some("Pi rocks"));
        assert_eq!(
            turn.tool_calls,
            vec![ToolCallSpec {
                id: "tu_1".into(),
                name: "hello".into(),
                input: json!({"name":"X"})
            }]
        );
    }

    #[tokio::test]
    async fn non_2xx_maps_to_error() {
        let body =
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad model"}}"#;
        let resp = format!("HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(resp, tx).await;
        let d = AnthropicDriver::new(base, "k".into(), "m".into());
        let err = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("400"), "{err}");
        assert!(err.contains("bad model"), "{err}");
    }

    // ── E5S13: compat flag fixtures (the mock proxy records the request) ──

    /// Split a recorded request into (header lines, body JSON).
    fn split_request(recorded: &str) -> (Vec<String>, Value) {
        let (head, body) = recorded.split_once("\n---\n").unwrap();
        let mut lines = head.lines();
        lines.next();
        let headers: Vec<String> = lines.map(|l| l.trim().to_lowercase()).collect();
        let body: Value = serde_json::from_str(body).unwrap();
        (headers, body)
    }

    /// System-message folding: the flag false (default) folds every system
    /// message into the top-level `system`; true keeps later system
    /// messages in-conversation.
    #[tokio::test]
    async fn e5s13_system_fold() {
        let convo = vec![
            json!({"role":"system","content":"HEAD"}),
            json!({"role":"user","content":"u1"}),
            json!({"role":"system","content":"MID"}),
        ];
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let d = AnthropicDriver::new(base, "k".into(), "m".into());
        d.complete(&convo, Box::new(|_| {})).await.unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        // default: the top-level system carries the folded texts, no
        // system-role message in the conversation.
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "HEAD\n\nMID", "cache_control": {"type": "ephemeral"}}])
        );
        assert!(!body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "system"));
        // flag true: the later system message rides the conversation.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"supportsMidConvoSystemMessages": true})).unwrap();
        let d = AnthropicDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.complete(&convo, Box::new(|_| {})).await.unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "HEAD", "cache_control": {"type": "ephemeral"}}])
        );
        let sys: Vec<&Value> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "system")
            .collect();
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0]["content"][0]["text"], json!("MID"));
    }

    /// `forceAdaptiveThinking`: the adaptive thinking block + effort, no
    /// budget-based max_tokens adjustment.
    #[tokio::test]
    async fn e5s13_adaptive_thinking() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"forceAdaptiveThinking": true})).unwrap();
        let meta = super::super::ThinkingMeta {
            reasoning: true,
            level_map: Some(json!({"high": "high", "off": null})),
            max_tokens: Some(128_000),
        };
        let d = AnthropicDriver::new(base, "k".into(), "m".into())
            .with_thinking(meta, Some("high".into()))
            .with_compat(compat);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        // no budget_tokens anywhere, and max_tokens stays the default.
        assert!(body["thinking"].get("budget_tokens").is_none());
        assert_eq!(body["max_tokens"], json!(4096));
    }

    /// E5S13 bug round 1: `Some("off")` — the level every "off" path puts
    /// on the driver slot (CLI `--thinking off`, `defaultThinkingLevel`,
    /// RPC/TUI set + cycle) — sends NO thinking block on either Anthropic
    /// branch: the adaptive one (no `thinking`/`output_config`) and the
    /// budget one (no `thinking`, unadjusted `max_tokens`).
    #[tokio::test]
    async fn e5s13_bug_round1_off_level_sends_no_thinking_block() {
        let meta = super::super::ThinkingMeta {
            reasoning: true,
            level_map: Some(json!({"high": "high", "off": null})),
            max_tokens: Some(128_000),
        };
        // Adaptive branch (forceAdaptiveThinking): pre-fix, Some("off")
        // sent `thinking: adaptive` + `output_config.effort: high`.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"forceAdaptiveThinking": true})).unwrap();
        let d = AnthropicDriver::new(base, "k".into(), "m".into())
            .with_thinking(meta.clone(), Some("off".into()))
            .with_compat(compat);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert!(body.get("thinking").is_none(), "{body}");
        assert!(body.get("output_config").is_none(), "{body}");
        assert_eq!(body["max_tokens"], json!(4096));
        // Budget branch: pre-fix (E5S2, same root cause), Some("off") sent
        // `thinking: enabled` + a 16384 budget + the max_tokens bump.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let d = AnthropicDriver::new(base, "k".into(), "m".into())
            .with_thinking(meta, Some("off".into()));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert!(body.get("thinking").is_none(), "{body}");
        assert_eq!(body["max_tokens"], json!(4096));
    }

    /// Session-affinity headers: sent when caching is active; the openrouter
    /// format sends x-session-id; `cacheWarming: off` strips them.
    #[tokio::test]
    async fn e5s13_session_affinity() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"sendSessionAffinityHeaders": true})).unwrap();
        let d = AnthropicDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.set_session_id(Some("sess-9"));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (headers, _) = split_request(&rx.recv().await.unwrap());
        assert!(
            headers.contains(&"x-session-affinity: sess-9".to_string()),
            "{headers:?}"
        );
        // openrouter format: x-session-id.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let compat: Compat = serde_json::from_value(
            json!({"sendSessionAffinityHeaders": true, "sessionAffinityFormat": "openrouter"}),
        )
        .unwrap();
        let d = AnthropicDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.set_session_id(Some("sess-9"));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (headers, _) = split_request(&rx.recv().await.unwrap());
        assert!(
            headers.contains(&"x-session-id: sess-9".to_string()),
            "{headers:?}"
        );
        // cacheWarming off (cache inactive): no affinity headers.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"sendSessionAffinityHeaders": true})).unwrap();
        let d = AnthropicDriver::new(base, "k".into(), "m".into())
            .with_compat(compat)
            .with_cache(false, false);
        d.set_session_id(Some("sess-9"));
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (headers, _) = split_request(&rx.recv().await.unwrap());
        assert!(!headers.iter().any(|h| h.contains("session")));
    }

    /// Long retention (PI_CACHE_RETENTION=long + supportsLongCacheRetention)
    /// adds the `1h` ttl to the cache_control markers.
    #[tokio::test]
    async fn e5s13_long_retention_ttl() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let d = AnthropicDriver::new(base, "k".into(), "m".into()).with_cache(true, true);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    /// `supportsCacheControlOnTools: false` (Fireworks-style): the markers
    /// stay off the tool definitions.
    #[tokio::test]
    async fn e5s13_cache_control_on_tools_flag() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base =
            mock::start_mock(mock::sse_response("event: message_stop\ndata: {}\n\n"), tx).await;
        let compat: Compat =
            serde_json::from_value(json!({"supportsCacheControlOnTools": false})).unwrap();
        let d = AnthropicDriver::new(base, "k".into(), "m".into()).with_compat(compat);
        d.complete(&mock::test_convo(), Box::new(|_| {}))
            .await
            .unwrap();
        let (_, body) = split_request(&rx.recv().await.unwrap());
        assert!(body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t.get("cache_control").is_none()));
        // the system marker stays.
        assert!(body["system"][0]["cache_control"].is_object());
    }

    /// E5S2: a signed thinking block streams as ThinkingDelta(s) +
    /// ThinkingEnd (before the text), and the turn carries the text +
    /// signature for replay.
    #[tokio::test]
    async fn e5s2_thinking_streams_with_signature() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sse = concat!(
            "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"thinking\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Let me \"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"think.\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"SIG123\"}}\n\n",
            "event: content_block_stop\ndata: {\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"index\":1,\"content_block\":{\"type\":\"text\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            "event: content_block_stop\ndata: {\"index\":1}\n\n",
            "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
        );
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = AnthropicDriver::new(base, "k".into(), "claude-sonnet-4-5".into());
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
        assert_eq!(turn.thinking.as_deref(), Some("Let me think."));
        assert_eq!(turn.thinking_signature.as_deref(), Some("SIG123"));
        assert_eq!(turn.text.as_deref(), Some("ok"));
        let joined = events.join("\n");
        let ti = events
            .iter()
            .position(|e| e.contains("ThinkingDelta"))
            .unwrap();
        let te = events
            .iter()
            .position(|e| e.contains("ThinkingEnd"))
            .unwrap();
        let tt = events.iter().position(|e| e.contains("TextDelta")).unwrap();
        assert!(ti < te && te < tt, "order: {joined}");
    }
}
