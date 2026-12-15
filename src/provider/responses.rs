//! OpenAI Responses-API driver (streaming, tool calls). Two wire variants
//! behind one module:
//! - `openai-responses`: the standard `POST {base}/responses` wire, used by
//!   the `opencode`/`opencode-go` gateway models (the E5S6 slice-b typed
//!   remainder, now live).
//! - `openai-codex-responses` (the `openai-codex` provider): the same
//!   `response.*` SSE stream at `POST {base}/codex/responses`
//!   (`chatgpt.com/backend-api`) with the ChatGPT auth headers (`Bearer`
//!   sign-in token + `chatgpt-account-id`), the `instructions` system field,
//!   and the codex request extras — per upstream
//!   `packages/ai/src/api/openai-codex-responses.ts` (pinned 64a15f4, the
//!   SSE transport; the WebSocket transport is E5S13 territory).
//!
//! Request/response shapes per upstream `openai-responses-shared.ts`
//! (`convertResponsesMessages` / `processResponsesStream`, v0 subset: no
//! grammar/custom tools, no configuration_update items, no encrypted
//! reasoning replay).
use crate::model::{AssistantTurn, ModelDriver, StreamDelta, ToolCallSpec, Usage};
use crate::provider::compat::{self, Compat, PromptCacheKeyMode};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;

#[derive(Debug)]
pub struct ResponsesDriver {
    base_url: String,
    api_key: String,
    model: String,
    client: reqwest::Client,
    /// `Some(chatgpt_account_id)` = the codex-backend wire variant
    /// (`openai-codex` provider); `None` = the standard openai-responses.
    codex_account: Option<String>,
    /// E5S2: thinking metadata (catalog) + the active thinking level
    /// (shared slot — the driver is an `Arc`, swapped per model).
    pub meta: super::ThinkingMeta,
    pub thinking: std::sync::Arc<std::sync::RwLock<Option<String>>>,
    /// E5S13: the resolved compat surface (catalog + models.json).
    compat: Compat,
    /// E5S13: the retry policy (settings `retry.*`).
    retry: super::RetryPolicy,
    /// E5S13: `(cache active, long retention)` — `cacheWarming` + `PI_CACHE_RETENTION`.
    cache: (bool, bool),
    /// E5S13: the session id (prompt-cache key).
    session_id: std::sync::Arc<std::sync::RwLock<Option<String>>>,
    /// E5S7: the models.json header chain (resolved values); an explicit
    /// `authorization` entry replaces the driver's default bearer.
    extra_headers: std::collections::BTreeMap<String, String>,
}

impl ResponsesDriver {
    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        Self {
            base_url,
            api_key,
            model,
            client: reqwest::Client::new(),
            codex_account: None,
            meta: super::ThinkingMeta::default(),
            thinking: std::sync::Arc::new(std::sync::RwLock::new(None)),
            compat: Compat::default(),
            retry: super::RetryPolicy::default(),
            cache: (true, false),
            session_id: std::sync::Arc::new(std::sync::RwLock::new(None)),
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    /// E5S7: the models.json header chain (resolved values ride the
    /// request; an explicit `authorization` entry replaces the bearer).
    pub fn with_headers(mut self, headers: std::collections::BTreeMap<String, String>) -> Self {
        self.extra_headers = headers;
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

    /// E5S13: `(cache active, long retention)` from `cacheWarming` +
    /// `PI_CACHE_RETENTION`.
    pub fn with_cache(mut self, active: bool, long: bool) -> Self {
        self.cache = (active, long);
        self
    }

    /// E5S13: the session id (prompt-cache key).
    pub fn set_session_id(&self, session_id: Option<&str>) {
        *self.session_id.write().unwrap() = session_id.map(str::to_string);
    }

    /// The codex-backend variant (openai-codex provider): the ChatGPT
    /// sign-in token as bearer + the account id for the `chatgpt-account-id`
    /// header (upstream `buildSSEHeaders`).
    pub fn with_codex(mut self, account_id: String) -> Self {
        self.codex_account = Some(account_id);
        self
    }

    /// E5S2: attach the catalog thinking metadata + the current level.
    pub fn with_thinking(mut self, meta: super::ThinkingMeta, level: Option<String>) -> Self {
        self.meta = meta;
        self.thinking = std::sync::Arc::new(std::sync::RwLock::new(level));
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

    /// Upstream `resolveCodexUrl`: a base ending in `/codex/responses` is
    /// used as-is, `/codex` gets `/responses`, anything else gets
    /// `/codex/responses` appended.
    fn endpoint(&self) -> String {
        if self.codex_account.is_some() {
            let raw = self.base_url.trim_end_matches('/').to_string();
            if raw.ends_with("/codex/responses") {
                raw
            } else if raw.ends_with("/codex") {
                format!("{raw}/responses")
            } else {
                format!("{raw}/codex/responses")
            }
        } else {
            format!("{}/responses", self.base_url.trim_end_matches('/'))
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

    /// pi-format conversation -> Responses `input` items. The leading
    /// system message becomes the `instructions` field on the codex wire
    /// (upstream `includeSystemPrompt: false` + `getInitialSystemMessage`)
    /// and a `developer`/`system` instruction item on the standard wire
    /// (upstream `instructionRole`: reasoning models use `developer`).
    /// `codex` selects the instructions-field form.
    fn map_input(&self, convo: &[Value], codex: bool) -> (Option<String>, Vec<Value>) {
        let mut instructions: Option<String> = None;
        let mut items: Vec<Value> = Vec::new();
        let mut msg_index = 0usize;
        for m in convo {
            match m.get("role").and_then(Value::as_str) {
                Some("system") => {
                    let text = Self::text_of(m.get("content"));
                    if text.trim().is_empty() {
                        continue;
                    }
                    // v0: the first system message is THE system prompt
                    // (the pi conversation carries one leading system
                    // message; mid-convo system updates are dropped —
                    // the compat `supportsMidConvoSystemMessages` flag is
                    // E5S13 territory).
                    if instructions.is_none() {
                        if codex {
                            instructions = Some(text);
                        } else {
                            // Upstream instructionRole: reasoning models
                            // (developer-role support on by default) send
                            // `developer`, the rest `system`.
                            let role = if self.meta.reasoning {
                                "developer"
                            } else {
                                "system"
                            };
                            items.push(json!({"role":role,"content":text}));
                        }
                    }
                }
                Some("user") => {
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
                    let text = Self::text_of(m.get("content"));
                    if images.is_empty() {
                        items.push(
                            json!({"role":"user","content":[{"type":"input_text","text":text}]}),
                        );
                    } else {
                        let mut parts: Vec<Value> = Vec::new();
                        if !text.is_empty() {
                            parts.push(json!({"type":"input_text","text":text}));
                        }
                        for (mime, data) in &images {
                            parts.push(json!({"type":"input_image","detail":"auto","image_url":format!("data:{mime};base64,{data}")}));
                        }
                        items.push(json!({"role":"user","content":parts}));
                    }
                }
                Some("assistant") => {
                    let mut out: Vec<Value> = Vec::new();
                    if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                        let mut text_block = 0usize;
                        for b in blocks {
                            match b.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    let t =
                                        b.get("text").and_then(Value::as_str).unwrap_or_default();
                                    if t.is_empty() {
                                        continue;
                                    }
                                    let id = if text_block == 0 {
                                        format!("msg_pi_{msg_index}")
                                    } else {
                                        format!("msg_pi_{msg_index}_{text_block}")
                                    };
                                    text_block += 1;
                                    out.push(json!({
                                        "type": "message",
                                        "role": "assistant",
                                        "content": [{"type":"output_text","text":t,"annotations":[]}],
                                        "status": "completed",
                                        "id": id,
                                    }));
                                }
                                Some("toolCall") => {
                                    out.push(json!({
                                        "type": "function_call",
                                        "call_id": b.get("id").cloned().unwrap_or(Value::Null),
                                        "name": b.get("name").cloned().unwrap_or(Value::Null),
                                        "arguments": b.get("input").or_else(|| b.get("arguments")).cloned().unwrap_or(json!({})).to_string(),
                                    }));
                                }
                                _ => {} // thinking blocks are dropped in v0
                            }
                        }
                    }
                    if !out.is_empty() {
                        msg_index += 1;
                        items.extend(out);
                    }
                }
                Some("toolResult") => {
                    items.push(json!({
                        "type": "function_call_output",
                        "call_id": m.get("toolCallId").cloned().unwrap_or(Value::Null),
                        "output": Self::text_of(m.get("content")),
                    }));
                }
                _ => {} // custom/unknown roles are skipped in v0
            }
        }
        (instructions, items)
    }

    /// The system message's `toolsAdded` -> Responses function tools
    /// (no `strict` — the catalog carries no per-model strict flag; the
    /// grammar-tool surface is E5S13 territory).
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
                        "name": name,
                        "description": d.get("description").cloned().unwrap_or(Value::Null),
                        "parameters": d.get("parameters").cloned().unwrap_or(json!({"type":"object"})),
                    })
                })
            })
            .collect()
    }

    /// E5S2: the `reasoning` body field. Level set → the mapped (else
    /// identity) effort + `summary: auto`; level off → the catalog `off`
    /// mapping (upstream `thinkingLevelMap.off ?? "none"`; a null `off`
    /// omits the field).
    fn reasoning_field(meta: &super::ThinkingMeta, level: Option<&str>) -> Option<Value> {
        if !meta.reasoning {
            return None;
        }
        match level {
            Some(l) => Some(json!({
                "effort": meta.level(l).unwrap_or_else(|| l.to_string()),
                "summary": "auto",
            })),
            None => {
                let off = meta.level_map.as_ref().and_then(|m| m.get("off")).cloned();
                match off {
                    Some(Value::Null) => None,
                    Some(v) => Some(json!({"effort": v})),
                    None => Some(json!({"effort": "none"})),
                }
            }
        }
    }

    async fn complete_impl<'a>(
        &'a self,
        convo: &'a [Value],
        mut on_delta: Box<dyn FnMut(StreamDelta) + Send + 'a>,
    ) -> Result<AssistantTurn> {
        let codex = self.codex_account.is_some();
        // E5S13: mid-convo system messages — the flag false (default)
        // collapses later system messages into the leading one (the codex
        // wire carries a single `instructions` field and always collapses).
        let collapsed;
        let convo: &[Value] = if codex || self.compat.mid_convo_system_messages() {
            convo
        } else {
            collapsed = compat::collapse_system_messages(convo);
            &collapsed
        };
        let (instructions, input) = self.map_input(convo, codex);
        let tools = Self::tools_from(convo);
        let level = self.thinking.read().unwrap().clone();
        let mut body = json!({"model":self.model,"stream":true,"store":false,"input":input});
        if codex {
            // Upstream codex body: the system prompt as `instructions`
            // (never empty), the fixed low verbosity, tool_choice auto,
            // parallel tool calls, and the encrypted-reasoning include
            // (always on the codex wire).
            body["instructions"] = json!(instructions
                .clone()
                .unwrap_or_else(|| "You are a helpful assistant.".to_string()));
            body["text"] = json!({"verbosity":"low"});
            body["tool_choice"] = json!("auto");
            body["parallel_tool_calls"] = json!(true);
        }
        if !tools.is_empty() {
            body["tools"] = json!(tools);
        }
        if let Some(reasoning) = Self::reasoning_field(&self.meta, level.as_deref()) {
            body["reasoning"] = reasoning;
        }
        // Upstream: the encrypted-reasoning include rides the wire on the
        // codex variant always, and on the standard wire only when an
        // explicit reasoning effort is sent (not the off-level branch).
        if codex || level.is_some() {
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        // E5S13: prompt-cache key (upstream openai-responses: the clamped
        // session id per `promptCacheKeyMode`; the long-retention
        // `prompt_cache_options.ttl` shape is model-dependent upstream and
        // stays out of the v0 slice — documented).
        if self.cache.0 {
            let mode = self
                .compat
                .prompt_cache_key_mode
                .unwrap_or(PromptCacheKeyMode::Auto);
            let supports_key = !matches!(mode, PromptCacheKeyMode::Disabled);
            if supports_key {
                let session = self.session_id.read().unwrap().clone();
                if let Some(key) = compat::clamp_prompt_cache_key(session.as_deref()) {
                    body["prompt_cache_key"] = serde_json::json!(key);
                }
            }
        }
        let resp = super::send_with_retry_with(
            || {
                let mut req = self
                    .client
                    .post(self.endpoint())
                    .header("accept", "text/event-stream")
                    .json(&body);
                // E5S7: an explicit `authorization` header (authHeader)
                // replaces the default bearer instead of duplicating it.
                if !super::has_explicit_authorization(&self.extra_headers) {
                    req = req.bearer_auth(&self.api_key);
                }
                req = super::apply_extra_headers(req, &self.extra_headers);
                if let Some(account) = &self.codex_account {
                    req = req
                        .header("chatgpt-account-id", account)
                        .header("OpenAI-Beta", "responses=experimental")
                        .header("originator", "pi");
                }
                req
            },
            &self.retry,
        )
        .await
        .map_err(|f| anyhow::anyhow!("{}", f.message("openai")))?;

        // Slot state per output index (upstream `ResponsesOutputSlot`).
        #[derive(Debug)]
        enum Slot {
            Text {
                content_index: u32,
                text: String,
                started: bool,
            },
            Tool {
                content_index: u32,
                id: String,
                name: String,
                args: String,
            },
            Thinking {
                text: String,
            },
        }
        let mut slots: std::collections::BTreeMap<u32, Slot> = std::collections::BTreeMap::new();
        // Output indices whose end event already went out (the done arm
        // closes each block exactly once; the defensive stream-end close
        // skips closed slots, and a duplicate done is a no-op).
        let mut closed: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        let mut next_content_index = 0u32;
        let mut usage = Usage::default();
        let mut terminal = false;
        let mut buf = String::new();
        let label = if codex {
            "openai-codex"
        } else {
            "openai-responses"
        };
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("responses stream error")?;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].to_string();
                buf.drain(..=pos);
                let line = line.trim_end_matches('\r').trim();
                let Some(payload) = line.strip_prefix("data:") else {
                    continue;
                };
                let payload = payload.trim();
                if payload.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                let etype = v.get("type").and_then(Value::as_str).unwrap_or("");
                let idx = v.get("output_index").and_then(Value::as_u64).unwrap_or(0) as u32;
                match etype {
                    "error" => {
                        let code = v.get("code").and_then(Value::as_str);
                        let message = v
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .or_else(|| v.get("message").and_then(Value::as_str));
                        bail!(
                            "{label} stream error: {:?} {message:?}",
                            code,
                            message = message.unwrap_or("")
                        );
                    }
                    "response.output_item.added" => {
                        let item = v.get("item").cloned().unwrap_or(Value::Null);
                        if slots.contains_key(&idx) {
                            continue;
                        }
                        let ci = next_content_index;
                        next_content_index += 1;
                        match item.get("type").and_then(Value::as_str) {
                            Some("message") => {
                                slots.insert(
                                    idx,
                                    Slot::Text {
                                        content_index: ci,
                                        text: String::new(),
                                        started: false,
                                    },
                                );
                            }
                            Some("function_call") => {
                                let id = item
                                    .get("call_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                let name = item
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                let initial = item
                                    .get("arguments")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                on_delta(StreamDelta::ToolCallStart {
                                    index: ci,
                                    id: id.clone(),
                                    name: name.clone(),
                                    initial_args: if initial.is_empty() {
                                        Value::Null
                                    } else {
                                        serde_json::from_str(&initial).unwrap_or(Value::Null)
                                    },
                                });
                                if !initial.is_empty() {
                                    on_delta(StreamDelta::ToolCallDelta {
                                        index: ci,
                                        delta: initial.clone(),
                                    });
                                }
                                slots.insert(
                                    idx,
                                    Slot::Tool {
                                        content_index: ci,
                                        id,
                                        name,
                                        args: initial,
                                    },
                                );
                            }
                            Some("reasoning") => {
                                slots.insert(
                                    idx,
                                    Slot::Thinking {
                                        text: String::new(),
                                    },
                                );
                            }
                            _ => {}
                        }
                    }
                    "response.output_text.delta" => {
                        if let Some(Slot::Text {
                            content_index: ci,
                            text,
                            started,
                        }) = slots.get_mut(&idx)
                        {
                            if !*started {
                                *started = true;
                                on_delta(StreamDelta::TextStart { index: *ci });
                            }
                            let d = v.get("delta").and_then(Value::as_str).unwrap_or("");
                            text.push_str(d);
                            on_delta(StreamDelta::TextDelta {
                                index: *ci,
                                delta: d.to_string(),
                            });
                        }
                    }
                    "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                        if let Some(Slot::Thinking { text }) = slots.get_mut(&idx) {
                            let d = v.get("delta").and_then(Value::as_str).unwrap_or("");
                            text.push_str(d);
                            on_delta(StreamDelta::ThinkingDelta {
                                delta: d.to_string(),
                            });
                        }
                    }
                    "response.function_call_arguments.delta" => {
                        if let Some(Slot::Tool {
                            content_index: ci,
                            args,
                            ..
                        }) = slots.get_mut(&idx)
                        {
                            let d = v.get("delta").and_then(Value::as_str).unwrap_or("");
                            args.push_str(d);
                            on_delta(StreamDelta::ToolCallDelta {
                                index: *ci,
                                delta: d.to_string(),
                            });
                        }
                    }
                    "response.function_call_arguments.done" => {
                        // The finalized arguments replace the accumulated
                        // fragments (upstream `ToolCallArgumentsStream::replace`).
                        if let Some(Slot::Tool {
                            content_index: ci,
                            args,
                            ..
                        }) = slots.get_mut(&idx)
                        {
                            if let Some(final_args) = v.get("arguments").and_then(Value::as_str) {
                                let extra = if final_args.starts_with(&**args) {
                                    Some(final_args[args.len()..].to_string())
                                } else if args.is_empty() {
                                    Some(final_args.to_string())
                                } else {
                                    None
                                };
                                *args = final_args.to_string();
                                if let Some(e) = extra {
                                    on_delta(StreamDelta::ToolCallDelta {
                                        index: *ci,
                                        delta: e,
                                    });
                                }
                            }
                        }
                    }
                    "response.output_item.done" => {
                        // Close the block exactly once: a duplicate done
                        // (or the defensive stream-end close) must not
                        // re-emit the end event (WP-802: each end event
                        // exactly once per block).
                        if let Some(slot) = slots.get(&idx) {
                            if closed.insert(idx) {
                                match slot {
                                    Slot::Text {
                                        content_index: ci,
                                        text,
                                        ..
                                    } => {
                                        on_delta(StreamDelta::TextEnd {
                                            index: *ci,
                                            content: text.clone(),
                                        });
                                    }
                                    Slot::Tool {
                                        content_index: ci,
                                        id,
                                        name,
                                        args,
                                    } => {
                                        let parsed = if args.trim().is_empty() {
                                            json!({})
                                        } else {
                                            serde_json::from_str(args).unwrap_or(json!({}))
                                        };
                                        on_delta(StreamDelta::ToolCallEnd {
                                            index: *ci,
                                            tool_call: json!({"type":"toolCall","id":id,"name":name,"arguments":parsed}),
                                        });
                                    }
                                    Slot::Thinking { text } => {
                                        on_delta(StreamDelta::ThinkingEnd {
                                            content: text.clone(),
                                            signature: None,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    "response.completed" | "response.incomplete" => {
                        terminal = true;
                        if let Some(u) = v.pointer("/response/usage") {
                            let cached = u
                                .pointer("/input_tokens_details/cached_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let cache_write = u
                                .pointer("/input_tokens_details/cache_write_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                            usage.input = input.saturating_sub(cached + cache_write);
                            usage.output =
                                u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                            usage.cache_read = cached;
                            usage.cache_write = cache_write;
                        }
                    }
                    "response.failed" => {
                        let code = v.pointer("/response/error/code").and_then(Value::as_str);
                        let message = v
                            .pointer("/response/error/message")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        bail!("{label} response failed: {code:?} {message}");
                    }
                    _ => {}
                }
            }
        }
        if !terminal {
            bail!("{label} stream ended without a terminal event");
        }
        // WP-802: stream-end events for anything the wire never closed
        // (defensive — the done events above close each block; closed
        // slots are skipped so the close fires at most once).
        for (idx, slot) in &slots {
            if closed.contains(idx) {
                continue;
            }
            match slot {
                Slot::Text {
                    content_index: ci,
                    text,
                    started,
                } if *started => {
                    on_delta(StreamDelta::TextEnd {
                        index: *ci,
                        content: text.clone(),
                    });
                }
                Slot::Tool {
                    content_index: ci,
                    id,
                    name,
                    args,
                } => {
                    let parsed = if args.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(args).unwrap_or(json!({}))
                    };
                    on_delta(StreamDelta::ToolCallEnd {
                        index: *ci,
                        tool_call: json!({"type":"toolCall","id":id,"name":name,"arguments":parsed}),
                    });
                }
                Slot::Thinking { .. } => {}
                // Guarded arms don't count for exhaustiveness: the
                // not-started Text arm has nothing to close.
                _ => {}
            }
        }
        let mut text_parts: Vec<String> = Vec::new();
        let mut thinking_parts: Vec<String> = Vec::new();
        let mut tool_calls: Vec<ToolCallSpec> = Vec::new();
        for (_idx, slot) in slots {
            match slot {
                Slot::Text { text, .. } if !text.is_empty() => text_parts.push(text),
                Slot::Thinking { text } if !text.is_empty() => thinking_parts.push(text),
                Slot::Tool { id, name, args, .. } => {
                    tool_calls.push(ToolCallSpec {
                        id,
                        name,
                        input: if args.trim().is_empty() {
                            json!({})
                        } else {
                            serde_json::from_str(&args).unwrap_or(json!({}))
                        },
                    });
                }
                _ => {}
            }
        }
        let text = text_parts.join("");
        let thinking = thinking_parts.join("");
        Ok(AssistantTurn {
            text: if text.is_empty() { None } else { Some(text) },
            tool_calls,
            usage,
            thinking: (!thinking.is_empty()).then_some(thinking),
            thinking_signature: None,
        })
    }
}

impl ModelDriver for ResponsesDriver {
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

    const TOOL_TURN: &str = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}\n",
        "\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}\n",
        "\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":\"\"}}\n",
        "\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"item_id\":\"fc_1\",\"delta\":\"{\\\"command\\\":\"}\n",
        "\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"item_id\":\"fc_1\",\"delta\":\"\\\"ls\\\"}\"}\n",
        "\n",
        "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":1,\"item_id\":\"fc_1\",\"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}\n",
        "\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}}\n",
        "\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":15,\"output_tokens\":7,\"input_tokens_details\":{\"cached_tokens\":5}}}}\n",
        "\n",
    );

    const TEXT_TURN: &str = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}\n",
        "\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":\"msg_1\",\"content_index\":0,\"delta\":\"done\"}\n",
        "\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}}\n",
        "\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n",
        "\n",
    );

    #[tokio::test]
    async fn standard_wire_streams_text_and_tool_calls() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(TEXT_TURN), tx).await;
        // gpt-5 is a reasoning model in the catalog: the system prompt rides
        // the `developer` instruction item (upstream instructionRole).
        let d = ResponsesDriver::new(base, "k".into(), "gpt-5".into()).with_thinking(
            super::super::ThinkingMeta {
                reasoning: true,
                level_map: None,
                max_tokens: None,
            },
            None,
        );
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap();
        assert_eq!(turn.text.as_deref(), Some("done"));
        assert_eq!(turn.usage.input, 10);
        assert_eq!(turn.usage.output, 2);
        // Request: {base}/responses, bearer, the input-item conversion
        // (system -> developer item for a reasoning model, assistant tool
        // calls -> function_call, toolResult -> function_call_output).
        let rec = rx.recv().await.unwrap();
        assert!(
            rec.lines()
                .next()
                .unwrap_or_default()
                .contains("POST /responses"),
            "{rec}"
        );
        assert!(
            rec.to_lowercase().contains("authorization: bearer k"),
            "{rec}"
        );
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(body["model"], "gpt-5");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert!(body.get("instructions").is_none(), "standard wire: {body}");
        assert_eq!(
            body["input"][0],
            json!({"role":"developer","content":"SYS PROMPT"})
        );
        assert_eq!(body["input"][2]["type"], "message"); // assistant text
        let fc = &body["input"][3];
        assert_eq!(fc["type"], "function_call");
        assert_eq!(fc["call_id"], "tc_9");
        assert_eq!(fc["name"], "bash");
        assert_eq!(fc["arguments"], "{\"command\":\"ls\"}");
        assert_eq!(body["input"][4]["type"], "function_call_output");
        assert_eq!(body["input"][4]["call_id"], "tc_9");
        assert_eq!(body["input"][4]["output"], "file.txt");
        // Reasoning model with the level off: the upstream off branch
        // (`thinkingLevelMap.off ?? "none"`), no summary field.
        assert_eq!(body["reasoning"], json!({"effort":"none"}), "{body}");
        assert!(body["reasoning"].get("summary").is_none(), "{body}");
        assert!(
            body.get("include").is_none(),
            "no level: no include: {body}"
        );
    }

    #[tokio::test]
    async fn tool_call_turn_assembles_arguments_and_usage() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(TOOL_TURN), tx).await;
        let d = ResponsesDriver::new(base, "k".into(), "gpt-5".into());
        let mut events = Vec::new();
        let turn = d
            .complete(
                &mock::test_convo(),
                Box::new(|ev: crate::model::StreamDelta| {
                    events.push(format!("{ev:?}"));
                }),
            )
            .await
            .unwrap();
        assert_eq!(turn.text, None);
        assert_eq!(
            turn.tool_calls,
            vec![ToolCallSpec {
                id: "call_1".into(),
                name: "bash".into(),
                input: json!({"command":"ls"})
            }]
        );
        assert_eq!(turn.usage.input, 10); // 15 - 5 cached
        assert_eq!(turn.usage.cache_read, 5);
        assert!(
            events.iter().any(|e| e.contains("ToolCallStart")),
            "{events:?}"
        );
        assert!(
            events.iter().any(|e| e.contains("ToolCallEnd")),
            "{events:?}"
        );
    }

    /// One text block + one tool block, both `output_item.done` (a normal
    /// turn), plus `response.completed`.
    const TEXT_AND_TOOL_TURN: &str = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}\n",
        "\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":\"msg_1\",\"content_index\":0,\"delta\":\"hi there\"}\n",
        "\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi there\"}]}}\n",
        "\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":\"\"}}\n",
        "\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"item_id\":\"fc_1\",\"delta\":\"{\\\"command\\\":\\\"ls\\\"}\"}\n",
        "\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}}\n",
        "\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_3\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n",
        "\n",
    );

    /// Same turn minus the two `output_item.done` events (the wire never
    /// closed the blocks; the defensive stream-end close must fire).
    const TEXT_AND_TOOL_TURN_NO_DONE: &str = concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[]}}\n",
        "\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":\"msg_1\",\"content_index\":0,\"delta\":\"hi there\"}\n",
        "\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":\"\"}}\n",
        "\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"item_id\":\"fc_1\",\"delta\":\"{\\\"command\\\":\\\"ls\\\"}\"}\n",
        "\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_4\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n",
        "\n",
    );

    /// Runs `sse` through the driver and returns (turn, event counts)
    /// with exactly the end-event tallies the WP-802 parity contract
    /// requires: one `TextEnd` + one `ToolCallEnd` per block.
    async fn end_event_counts(sse: &str) -> (AssistantTurn, usize, usize) {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = ResponsesDriver::new(base, "k".into(), "gpt-5".into());
        let mut events: Vec<StreamDelta> = Vec::new();
        let turn = d
            .complete(&mock::test_convo(), Box::new(|ev| events.push(ev)))
            .await
            .unwrap();
        let text_ends = events
            .iter()
            .filter(|e| matches!(e, StreamDelta::TextEnd { .. }))
            .count();
        let tool_ends = events
            .iter()
            .filter(|e| matches!(e, StreamDelta::ToolCallEnd { .. }))
            .count();
        (turn, text_ends, tool_ends)
    }

    /// Regression (WP3 bug round 1, finding 3): a normal turn (both blocks
    /// `output_item.done`) must emit each end event EXACTLY once — the
    /// done arm and the defensive stream-end close used to double-close
    /// every block (text_end: 2, toolcall_end: 2 per turn).
    #[tokio::test]
    async fn each_block_closes_exactly_once_on_a_normal_turn() {
        let (turn, text_ends, tool_ends) = end_event_counts(TEXT_AND_TOOL_TURN).await;
        assert_eq!(
            turn.text.as_deref(),
            Some("hi there"),
            "the turn still assembles"
        );
        assert_eq!(text_ends, 1, "one TextEnd for the text block");
        assert_eq!(tool_ends, 1, "one ToolCallEnd for the tool block");
    }

    /// Companion: when the wire never closes the blocks, the defensive
    /// stream-end close still fires exactly once per block (the close is
    /// not dead code, and not doubled).
    #[tokio::test]
    async fn defensive_stream_end_close_fires_exactly_once() {
        let (turn, text_ends, tool_ends) = end_event_counts(TEXT_AND_TOOL_TURN_NO_DONE).await;
        assert_eq!(turn.text.as_deref(), Some("hi there"));
        assert_eq!(text_ends, 1, "defensive TextEnd once");
        assert_eq!(tool_ends, 1, "defensive ToolCallEnd once");
    }

    #[tokio::test]
    async fn codex_wire_uses_account_headers_and_instructions_body() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(TEXT_TURN), tx).await;
        let d = ResponsesDriver::new(base, "tok".into(), "gpt-5.6-luna".into())
            .with_codex("acct-1".into());
        d.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx.recv().await.unwrap();
        let first = rec.lines().next().unwrap_or_default().to_string();
        assert!(first.contains("POST /codex/responses"), "{first}");
        let lower = rec.to_lowercase();
        assert!(lower.contains("authorization: bearer tok"), "{rec}");
        assert!(lower.contains("chatgpt-account-id: acct-1"), "{rec}");
        assert!(
            lower.contains("openai-beta: responses=experimental"),
            "{rec}"
        );
        assert!(lower.contains("originator: pi"), "{rec}");
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(body["instructions"], "SYS PROMPT");
        assert_eq!(body["text"], json!({"verbosity":"low"}));
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert!(
            body["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| { i.get("role").and_then(Value::as_str) != Some("developer") }),
            "codex: the system prompt is `instructions`, not an input item: {body}"
        );
    }

    #[tokio::test]
    async fn reasoning_effort_and_off_wire() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let base = mock::start_mock(mock::sse_response(TEXT_TURN), tx).await;
        let meta = super::super::ThinkingMeta {
            reasoning: true,
            level_map: Some(json!({"low":"low","high":"xhigh","off":"none"})),
            max_tokens: None,
        };
        let d = ResponsesDriver::new(base, "k".into(), "gpt-5".into())
            .with_thinking(meta, Some("high".into()));
        d.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec = rx.recv().await.unwrap();
        let body: Value = serde_json::from_str(rec.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(
            body["reasoning"],
            json!({"effort":"xhigh","summary":"auto"}),
            "level map wins: {body}"
        );
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));

        // Level off: the tlm `off` mapping rides the wire.
        let (tx2, mut rx2) = tokio::sync::mpsc::channel(1);
        let base2 = mock::start_mock(mock::sse_response(TEXT_TURN), tx2).await;
        let d2 = ResponsesDriver::new(base2, "k".into(), "gpt-5".into()).with_thinking(
            super::super::ThinkingMeta {
                reasoning: true,
                level_map: Some(json!({"off":"none"})),
                max_tokens: None,
            },
            None,
        );
        d2.complete(
            &mock::test_convo(),
            Box::new(|_: crate::model::StreamDelta| {}),
        )
        .await
        .unwrap();
        let rec2 = rx2.recv().await.unwrap();
        let body2: Value = serde_json::from_str(rec2.split("---").nth(1).unwrap()).unwrap();
        assert_eq!(body2["reasoning"], json!({"effort":"none"}), "{body2}");
    }

    #[tokio::test]
    async fn missing_terminal_event_is_typed() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sse = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n";
        let base = mock::start_mock(mock::sse_response(sse), tx).await;
        let d = ResponsesDriver::new(base, "k".into(), "m".into());
        let err = d
            .complete(
                &mock::test_convo(),
                Box::new(|_: crate::model::StreamDelta| {}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("without a terminal event"), "{err}");
    }
}
