//! The shared runtime dispatch core (WP-1205/1206): the one
//! interpretation of the bridge v6 command surface over a stored
//! [`Extension`] + [`Pi`] — used by **both** transports: the stdio v6
//! process runtime ([`crate::process`]: the core writes a command line,
//! the runtime answers on stdout) and the in-process core target
//! ([`crate::core`]: the core calls a callback, the runtime returns a
//! JSON result). The handler semantics — the subscribed gate, the
//! decision defaults, the malformed-payload rule, the two-phase
//! `context_with_system` phases, the `tool_call` input echo — live
//! here once, so the two transports cannot drift.

use crate::pi::{Extension, ExtensionContext, Pi, ToolContext};
use crate::wire::{
    AgentEndEvent, AgentMessage, AgentStartEvent, AgentToolResult, AssistantMessage,
    AssistantMessageEvent, BeforeAgentStartEvent, ContextEvent, ContextWithSystemEvent, InputEvent,
    McpServersChangeEvent, MessageEndEvent, MessageStartEvent, MessageUpdateEvent, ModelRef,
    ModelSelectEvent, PaneBlocked, PaneKeyInput, SessionBeforeCompactEvent, SessionCompactEvent,
    SessionCompactFailedEvent, SessionShutdownEvent, SessionStartEvent, ThinkingLevelSelectEvent,
    ToolCallEvent, ToolResultEvent, TurnEndEvent, TurnStartEvent, UserBashEvent,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tokio::sync::oneshot;

/// The dispatch result of one core→extension command.
pub(crate) enum EventOutcome {
    /// Fire-and-forget (no response: the process runtime answers
    /// nothing, the core target's `on_event` returns NULL).
    FireAndForget,
    /// Decision command: the response carries this `data`
    /// (`Value::Null` = no subscriber / protocol default).
    Decision(Value),
}

/// The live context moves observed during an event dispatch (applied
/// by the caller after the handler ran, so the handler saw the
/// pre-update snapshot — the process runtime's lock order).
#[derive(Default)]
pub(crate) struct LiveUpdates {
    pub model: Option<ModelRef>,
    pub thinking_level: Option<String>,
}

/// The shared custom-pane state — the single source of the pane's
/// open/close/end semantics for **both** transports (the stdio v6
/// process runtime and the core vtable transport cannot drift). The
/// transports keep only the wire actions: what a fresh open emits
/// (stdio: the `pane_open` line; core: the first `pane_update` — the
/// host opens lazily on the first update, the core vtable has no
/// `pane_open` slot) and what the close emits.
///
/// **The pane opens on the component's first host call** — `update`
/// *or* `next_key` (sidecar order: the sidecar emits `pane_open` after
/// a successful factory, before the first update — a factory that
/// fails before that opens nothing; the Rust moment is the first host
/// call). A pane whose state is gone from the transport's map (ended /
/// removed) is no-op territory: no open, no keys, no close.
pub(crate) struct PaneState {
    /// Key waiters (FIFO, one per pending `Pane::next_key`).
    pub waiters: Mutex<VecDeque<oneshot::Sender<PaneKeyInput>>>,
    /// The `done` waiter (taken by the second `done`: no-op).
    pub done: Mutex<Option<oneshot::Sender<Value>>>,
    /// The pane opened (the first host call fired it).
    pub opened: AtomicBool,
    /// The `pane_close` went out (idempotent close).
    pub closed: AtomicBool,
    /// The `done(result)` value (stored before resolving).
    pub result: Mutex<Option<Value>>,
    /// The `custom`-negotiated `blocked` (carried by the fresh open's
    /// signal — the stdio `pane_open` line, the core first
    /// `pane_update`).
    pub blocked: Option<PaneBlocked>,
}

impl PaneState {
    #[must_use]
    pub fn new(blocked: Option<PaneBlocked>, done_tx: oneshot::Sender<Value>) -> Self {
        Self {
            waiters: Mutex::new(VecDeque::new()),
            done: Mutex::new(Some(done_tx)),
            opened: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            result: Mutex::new(None),
            blocked,
        }
    }

    /// The lazy open (the shared open semantics): `true` when *this*
    /// call opened the pane (the transport sends its open signal),
    /// `false` when the pane was already open (proceed, no signal).
    /// The caller looked the pane up in its live map first — a missing
    /// state means the pane is gone (ended / removed): no-op there.
    pub fn open(&self) -> bool {
        self.opened
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// The single `pane_close` (idempotent; only a pane that opened is
    /// closed — the sidecar closes only panes it opened): `true` once,
    /// on the call that fires the close (the transport emits its close
    /// signal then).
    pub fn close_once(&self) -> bool {
        if !self.opened.load(Ordering::SeqCst) {
            return false;
        }
        self.closed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// The `done(result)` value (stored before the done waiter
    /// resolves, so the end-of-pane `select` can read it even when the
    /// factory task finishes at the same instant).
    pub fn result(&self) -> Option<Value> {
        self.result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// The `event` field of a command line, typed (the wire shape both
/// transports receive).
pub(crate) fn event_of<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T, serde_json::Error> {
    let ev = v.get("event").cloned().unwrap_or(Value::Null);
    serde_json::from_value(ev)
}

/// A malformed event payload (the decision events' typed error).
pub(crate) fn malformed_payload(e: &serde_json::Error) -> String {
    format!("malformed event payload: {e}")
}

/// Dispatch one fire-and-forget or decision event. `ctx` is the
/// snapshot the handler sees; `subscribed` gates (the caller sends
/// only what it declared — the re-check is the protocol rule);
/// `report` is the transport's typed-error surface for a malformed
/// **decision** payload (fire-and-forget payloads are skipped
/// silently, as on the wire).
///
/// `session_shutdown` is a plain fire-and-forget here — the process
/// runtime layers its shutdown store + exit around the call.
pub(crate) fn dispatch_event(
    rtype: &str,
    v: &Value,
    ext: &dyn Extension,
    pi: &Pi,
    ctx: &ExtensionContext,
    subscribed: &dyn Fn(&str) -> bool,
    report: &dyn Fn(&str, &str),
) -> (EventOutcome, LiveUpdates) {
    match rtype {
        // ---- fire-and-forget events ----
        "session_start" => {
            if let Ok(ev) = event_of::<SessionStartEvent>(v) {
                if subscribed("session_start") {
                    ext.on_session_start(pi, &ev, ctx);
                }
            }
        }
        "agent_start" => {
            if let Ok(ev) = event_of::<AgentStartEvent>(v) {
                if subscribed("agent_start") {
                    ext.on_agent_start(pi, &ev, ctx);
                }
            }
        }
        "agent_end" => {
            if let Ok(ev) = event_of::<AgentEndEvent>(v) {
                if subscribed("agent_end") {
                    ext.on_agent_end(pi, &ev, ctx);
                }
            }
        }
        "turn_start" => {
            if let Ok(ev) = event_of::<TurnStartEvent>(v) {
                if subscribed("turn_start") {
                    ext.on_turn_start(pi, &ev, ctx);
                }
            }
        }
        "turn_end" => {
            if let Ok(ev) = event_of::<TurnEndEvent>(v) {
                if subscribed("turn_end") {
                    ext.on_turn_end(pi, &ev, ctx);
                }
            }
        }
        "message_start" => {
            if let Ok(ev) = event_of::<MessageStartEvent>(v) {
                if subscribed("message_start") {
                    ext.on_message_start(pi, &ev, ctx);
                }
            }
        }
        "message_update" => {
            if let Ok(ev) = event_of::<MessageUpdateEvent>(v) {
                if subscribed("message_update") {
                    ext.on_message_update(pi, &ev, ctx);
                }
            }
        }
        "message_end" => {
            if let Ok(ev) = event_of::<MessageEndEvent>(v) {
                if subscribed("message_end") {
                    ext.on_message_end(pi, &ev, ctx);
                }
            }
        }
        "session_compact" => {
            if let Ok(ev) = event_of::<SessionCompactEvent>(v) {
                if subscribed("session_compact") {
                    ext.on_session_compact(pi, &ev, ctx);
                }
            }
        }
        "session_compact_failed" => {
            if let Ok(ev) = event_of::<SessionCompactFailedEvent>(v) {
                if subscribed("session_compact_failed") {
                    ext.on_session_compact_failed(pi, &ev, ctx);
                }
            }
        }
        "mcp_servers_change" => {
            if let Ok(ev) = event_of::<McpServersChangeEvent>(v) {
                if subscribed("mcp_servers_change") {
                    ext.on_mcp_servers_change(pi, &ev, ctx);
                }
            }
        }
        "session_shutdown" => {
            if let Ok(ev) = event_of::<SessionShutdownEvent>(v) {
                if subscribed("session_shutdown") {
                    ext.on_session_shutdown(pi, &ev, ctx);
                }
            }
        }
        "set_model" => {
            if let Ok(ev) = event_of::<ModelSelectEvent>(v) {
                if subscribed("set_model") {
                    ext.on_model_select(pi, &ev, ctx);
                }
                // The view tracks the selection regardless of
                // subscriptions.
                return (
                    EventOutcome::FireAndForget,
                    LiveUpdates {
                        model: Some(ev.model),
                        thinking_level: None,
                    },
                );
            }
        }
        "set_thinking_level" => {
            if let Ok(ev) = event_of::<ThinkingLevelSelectEvent>(v) {
                if subscribed("set_thinking_level") {
                    ext.on_thinking_level_select(pi, &ev, ctx);
                }
                return (
                    EventOutcome::FireAndForget,
                    LiveUpdates {
                        model: None,
                        thinking_level: Some(ev.level),
                    },
                );
            }
        }

        // ---- decision commands ----
        "before_agent_start" => {
            let data = if subscribed("before_agent_start") {
                match event_of::<BeforeAgentStartEvent>(v) {
                    Ok(mut ev) => {
                        // The upstream `systemPrompt` getter: the
                        // top-level command field (threaded by the core
                        // — each peer sees the previous peer's final
                        // prompt), filled in so a handler can append to
                        // the current prompt (claude-rules parity).
                        ev.system_prompt = v
                            .get("systemPrompt")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        // The upstream `event.systemPromptOptions`
                        // (WP-1214): the top-level command field (the
                        // core's BuildSystemPromptOptions subset,
                        // threaded per peer with each peer's section
                        // changes applied), filled in so a handler
                        // reads the same options the original's
                        // `event.systemPromptOptions` carries.
                        ev.system_prompt_options = v
                            .get("systemPromptOptions")
                            .cloned()
                            .and_then(|o| serde_json::from_value(o).ok());
                        match ext.on_before_agent_start(pi, &ev, ctx) {
                            Some(r) => serde_json::to_value(r).unwrap(),
                            // No additions, no prompt change: the empty
                            // object (sidecar shape).
                            None => Value::Object(Default::default()),
                        }
                    }
                    Err(e) => {
                        report("before_agent_start", &malformed_payload(&e));
                        Value::Object(Default::default())
                    }
                }
            } else {
                Value::Null
            };
            return (EventOutcome::Decision(data), LiveUpdates::default());
        }
        "tool_call" => {
            let data = if subscribed("tool_call") {
                match event_of::<ToolCallEvent>(v) {
                    Ok(ev) => {
                        let r = ext.on_tool_call(pi, &ev, ctx);
                        // The response carries the final input (the
                        // Rust handler cannot mutate it, so it is
                        // always echoed back unchanged).
                        json!({ "result": r, "input": ev.input })
                    }
                    Err(e) => {
                        report("tool_call", &malformed_payload(&e));
                        json!({ "result": null, "input": v["event"]["input"] })
                    }
                }
            } else {
                Value::Null
            };
            return (EventOutcome::Decision(data), LiveUpdates::default());
        }
        "tool_result" => {
            let data = if subscribed("tool_result") {
                match event_of::<ToolResultEvent>(v) {
                    Ok(ev) => serde_json::to_value(ext.on_tool_result(pi, &ev, ctx)).unwrap(),
                    Err(e) => {
                        report("tool_result", &malformed_payload(&e));
                        Value::Null
                    }
                }
            } else {
                Value::Null
            };
            return (EventOutcome::Decision(data), LiveUpdates::default());
        }
        // v0 no-op: all handler phases run once on context_with_system
        // (sidecar contract — `context` is answered without running
        // anything).
        "context" => {
            return (EventOutcome::Decision(Value::Null), LiveUpdates::default());
        }
        "context_with_system" => {
            if !subscribed("context") && !subscribed("context_with_system") {
                return (EventOutcome::Decision(Value::Null), LiveUpdates::default());
            }
            let data = match event_of::<ContextWithSystemEvent>(v) {
                Ok(ev) => {
                    let mut current = ev.messages;
                    // Phase 1: `context` handlers see the conversation
                    // without system messages; the leading system
                    // message is restored (upstream
                    // `restoreSystemMessages`).
                    if subscribed("context") {
                        let visible: Vec<AgentMessage> = current
                            .iter()
                            .filter(|m| !matches!(m, AgentMessage::System(_)))
                            .cloned()
                            .collect();
                        if let Some(returned) = ext.on_context(
                            pi,
                            &ContextEvent {
                                kind: "context".into(),
                                messages: visible.clone(),
                            },
                            ctx,
                        ) {
                            if returned != visible {
                                let head = current
                                    .first()
                                    .cloned()
                                    .filter(|m| matches!(m, AgentMessage::System(_)));
                                current = match head {
                                    Some(h) => std::iter::once(h).chain(returned).collect(),
                                    None => returned,
                                };
                            }
                        }
                    }
                    // Phase 2: the full transcript; the output is used
                    // as-is.
                    if subscribed("context_with_system") {
                        if let Some(new_msgs) = ext.on_context_with_system(
                            pi,
                            &ContextWithSystemEvent {
                                kind: "context_with_system".into(),
                                messages: current.clone(),
                            },
                            ctx,
                        ) {
                            current = new_msgs;
                        }
                    }
                    serde_json::to_value(current).unwrap()
                }
                Err(e) => {
                    report("context_with_system", &malformed_payload(&e));
                    v["event"]["messages"].clone()
                }
            };
            return (EventOutcome::Decision(data), LiveUpdates::default());
        }
        "input" => {
            let data = if subscribed("input") {
                match event_of::<InputEvent>(v) {
                    Ok(ev) => match ext.on_input(pi, &ev, ctx) {
                        Some(r) => serde_json::to_value(r).unwrap(),
                        None => json!({ "action": "continue" }),
                    },
                    Err(e) => {
                        report("input", &malformed_payload(&e));
                        json!({ "action": "continue" })
                    }
                }
            } else {
                Value::Null
            };
            return (EventOutcome::Decision(data), LiveUpdates::default());
        }
        "user_bash" => {
            let data = if subscribed("user_bash") {
                match event_of::<UserBashEvent>(v) {
                    Ok(ev) => serde_json::to_value(ext.on_user_bash(pi, &ev, ctx)).unwrap(),
                    Err(e) => {
                        report("user_bash", &malformed_payload(&e));
                        Value::Null
                    }
                }
            } else {
                Value::Null
            };
            return (EventOutcome::Decision(data), LiveUpdates::default());
        }
        "session_before_compact" => {
            let data = if subscribed("session_before_compact") {
                match event_of::<SessionBeforeCompactEvent>(v) {
                    Ok(ev) => {
                        serde_json::to_value(ext.on_session_before_compact(pi, &ev, ctx)).unwrap()
                    }
                    Err(e) => {
                        report("session_before_compact", &malformed_payload(&e));
                        Value::Null
                    }
                }
            } else {
                Value::Null
            };
            return (EventOutcome::Decision(data), LiveUpdates::default());
        }

        // Unknown command types are filtered by the caller.
        _ => {}
    }
    (EventOutcome::FireAndForget, LiveUpdates::default())
}

/// The `command` dispatch: `Ok` = the handler's return value
/// (`None` = JSON `null`), `Err` = the typed error response.
pub(crate) async fn run_registered_command(
    pi: &Pi,
    ctx: &ExtensionContext,
    name: &str,
    args: &str,
) -> Result<Option<Value>, String> {
    match pi.commands().iter().find(|c| c.name == name) {
        None => Err(format!("Unknown command: {name}")),
        Some(c) => Ok((c.handler)(args.to_string(), ctx, pi).await),
    }
}

/// The `shortcut` dispatch (case-insensitive key, upstream Map
/// semantics); `Err` = the typed error response (the key as received).
pub(crate) async fn run_registered_shortcut(
    pi: &Pi,
    ctx: &ExtensionContext,
    key: &str,
) -> Result<(), String> {
    let key_lc = key.to_lowercase();
    match pi
        .shortcuts()
        .iter()
        .find(|s| s.key.to_lowercase() == key_lc)
    {
        None => Err(format!("No extension shortcut for key: {key}")),
        Some(s) => {
            (s.handler)(ctx, pi).await;
            Ok(())
        }
    }
}

/// The `extension_tool_call` dispatch: `Err` = unknown tool (the typed
/// error response); a handler failure is an `isError` result (upstream
/// `AgentTool.execute` converts throws the same way).
pub(crate) async fn run_registered_tool(
    pi: &Pi,
    ctx: &ExtensionContext,
    name: &str,
    input: Value,
) -> Result<AgentToolResult, String> {
    match pi.tools().iter().find(|t| t.name == name) {
        None => Err(format!("Unknown extension tool: {name}")),
        Some(t) => {
            let tc = ToolContext::new(ctx, &*pi.transport);
            Ok(match (t.execute)(input, &tc).await {
                Ok(result) => result,
                Err(msg) => AgentToolResult::error(msg),
            })
        }
    }
}

/// The `provider_stream` model validation (the ack-error messages).
pub(crate) fn find_provider_model<'p>(
    pi: &'p Pi,
    model: &ModelRef,
) -> Result<&'p crate::pi::Provider, String> {
    if model.provider.is_empty() || model.id.is_empty() {
        return Err("provider_stream needs a model with provider and id".to_string());
    }
    match pi.providers().iter().find(|p| p.name == model.provider) {
        Some(p) => {
            if p.config.models.iter().any(|m| m.id == model.id) {
                Ok(p)
            } else {
                Err(format!(
                    "extension provider {} has no model {}",
                    p.name, model.id
                ))
            }
        }
        None => Err(format!("unknown extension provider: {}", model.provider)),
    }
}

/// The terminal `error` event for a failed provider stream (upstream
/// `providerErrorEvent` shape: `stopReason "error"` + `errorMessage`).
pub(crate) fn provider_error_event(model: &ModelRef, error: &str) -> AssistantMessageEvent {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    AssistantMessageEvent::Error {
        reason: "error".into(),
        error: AgentMessage::Assistant(AssistantMessage {
            content: Vec::new(),
            api: model.api.clone(),
            provider: Some(model.provider.clone()),
            model: Some(model.id.clone()),
            usage: Some(crate::wire::Usage {
                input: Some(0),
                output: Some(0),
                cache_read: Some(0),
                cache_write: Some(0),
                total_tokens: Some(0),
                ..Default::default()
            }),
            stop_reason: Some("error".into()),
            error_message: Some(error.to_string()),
            timestamp: Some(Value::from(now)),
            ..Default::default()
        }),
    }
}
