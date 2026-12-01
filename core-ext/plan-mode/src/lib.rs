//! The `plan-mode` core extension (WP-1216, ADR 0005) — the upstream
//! `plan-mode/` example ported to a cdylib: the deep-API reference
//! port (the only port exercising the full extension surface —
//! flag/commands/shortcut registration, tool-call blocking, context
//! filtering, `before_agent_start` injection, `turn_end`/`agent_end`
//! tracking, `getActiveTools`/`setActiveTools`, `appendEntry` state
//! persistence + the session-entries resume-restore scan,
//! `sendMessage`/`sendUserMessage`, and the
//! `select`/`editor`/`notify`/`setStatus`/`setWidget` UI).
//!
//! Upstream mapping (the porting guide `docs/core-ext-porting-guide.md`
//! has the full table):
//! - the factory-captured `pi`/state closure scope → the [`PlanMode`]
//!   struct (`state: Arc<Mutex<_>>`, captured by the command/shortcut
//!   handlers registered in `init`);
//! - `ctx.sessionManager.getEntries()` (session_start) →
//!   [`SessionStartEvent::entries`] (the core fills it from the session
//!   file);
//! - the theme calls (`theme.fg`, `theme.strikethrough`) → identity:
//!   the pi-rust TUI renders status/widget text plain (no theme
//!   channels over the ABI — the documented cosmetic delta);
//! - `setWidget("plan-todos", …)` → [`ExtensionUI::set_widget`]: the
//!   request lands in the TUI event log (the sidecar's default arm —
//!   recorded, not rendered; the pi-rust TUI has no widget area — the
//!   status footer carries the progress instead);
//! - the dialog `await`s in the fire-and-forget handlers →
//!   [`block_on`] (the core's UI round-trip is a synchronous vtable
//!   call: the future completes on its first poll, no runtime needed).

use std::sync::{Arc, Mutex};

use pi_ext::pi::{
    AgentEndEvent, AgentMessage, BeforeAgentStartEvent, BeforeAgentStartResult, Command,
    ContentBlock, ContextWithSystemEvent, Extension, ExtensionContext, Flag, FlagKind,
    MessageContent, NotifyKind, Pi, SendUserMessageOptions, SessionStartEvent, Shortcut,
    ToolCallEvent, ToolCallEventResult, TurnEndEvent, UiDialogOptions,
};
use serde_json::{json, Value};

pub mod patterns;

// =====================================================================
// the tool lists (index.ts)
// =====================================================================

/// Read-only exploration tools (the original's `PLAN_MODE_TOOLS`).
const PLAN_MODE_TOOLS: &[&str] = &["read", "bash", "grep", "find", "ls", "questionnaire"];
/// Full-access tools (the original's `NORMAL_MODE_TOOLS`).
const NORMAL_MODE_TOOLS: &[&str] = &["read", "bash", "edit", "write"];
/// The built-in write tools disabled in plan mode.
const PLAN_MODE_DISABLED_TOOLS: &[&str] = &["edit", "write"];

/// The injected plan-mode context (verbatim from the original).
const PLAN_MODE_CONTEXT: &str = r#"[PLAN MODE ACTIVE]
You are in plan mode - a read-only exploration mode for safe code analysis.

Restrictions:
- Built-in edit and write tools are disabled
- Other currently active tools remain available
- Bash is restricted to an allowlist of read-only commands

Ask clarifying questions using the questionnaire tool.
Use brave-search skill via bash for web research.

Create a detailed numbered plan under a "Plan:" header:

Plan:
1. First step description
2. Second step description
...

Do NOT attempt to make changes - just describe what you would do."#;

// =====================================================================
// state (the original's factory-closure scope)
// =====================================================================

/// The plan-mode state (upstream `planModeEnabled` / `executionMode` /
/// `todoItems` / `toolsBeforePlanMode`).
#[derive(Debug, Default)]
struct PlanState {
    enabled: bool,
    todos: Vec<patterns::TodoItem>,
    executing: bool,
    tools_before_plan_mode: Option<Vec<String>>,
}

/// The extension. The state is `Arc`'d so the command/shortcut
/// handlers (which receive only `ctx` + `pi`, no `self`) reach the same
/// state the event handlers do (the upstream factory closure captures
/// both — one scope, one state).
pub struct PlanMode {
    state: Arc<Mutex<PlanState>>,
}

impl Default for PlanMode {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanMode {
    /// Build the extension.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(PlanState::default())),
        }
    }
}

// =====================================================================
// helpers
// =====================================================================

/// Block on a future with no runtime (std-only): the core's dialog
/// round-trip is a SYNCHRONOUS vtable call — the future completes on
/// its first poll — so the loop below returns immediately. The
/// `Pending` arm is a safety net (it spins; a yielding future is a
/// transport contract violation, not a supported case).
fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    fn raw_waker() -> RawWaker {
        fn no_op(_: *const ()) {}
        fn clone(p: *const ()) -> RawWaker {
            RawWaker::new(p, &VTABLE)
        }
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, no_op, no_op, no_op);
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    let waker = unsafe { Waker::from_raw(raw_waker()) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

/// The assistant text of a wire message (upstream `getTextContent`):
/// the `text` + `thinking` blocks joined with `\n` (reasoning-max
/// models put the `[DONE:n]` tags and plan drafts in thinking).
fn assistant_text(m: &AgentMessage) -> Option<String> {
    let AgentMessage::Assistant(a) = m else {
        return None;
    };
    Some(
        a.content
            .iter()
            .map(|b| match b {
                ContentBlock::Text { text, .. } => text.clone(),
                ContentBlock::Thinking { thinking, .. } => thinking.clone(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The same, for a session entry's `message` (the resume-restore scan
/// works on raw entry JSON).
fn assistant_text_entry(v: &Value) -> Option<String> {
    if v.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let content = v.get("content")?.as_array()?;
    Some(
        content
            .iter()
            .filter_map(|b| match b.get("type").and_then(Value::as_str) {
                Some("text") => b.get("text").and_then(Value::as_str).map(str::to_string),
                Some("thinking") => b
                    .get("thinking")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// A `[PLAN MODE ACTIVE]` marker in user content (the context filter's
/// text branch, string or text blocks).
fn contains_plan_marker(content: &MessageContent) -> bool {
    const MARKER: &str = "[PLAN MODE ACTIVE]";
    match content {
        MessageContent::Text(t) => t.contains(MARKER),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text, .. } if text.contains(MARKER))),
    }
}

/// `uniqueToolNames` (index.ts).
fn unique_tool_names(names: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for n in names {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// `getPlanModeTools` (index.ts): the non-disabled actives + the
/// plan-mode tools, deduped in order.
fn plan_mode_tools(active: &[String]) -> Vec<String> {
    let mut out: Vec<String> = active
        .iter()
        .filter(|n| !PLAN_MODE_DISABLED_TOOLS.contains(&n.as_str()))
        .cloned()
        .collect();
    for t in PLAN_MODE_TOOLS {
        out.push((*t).to_string());
    }
    unique_tool_names(out)
}

/// `getNormalModeTools` (index.ts): the normal tools + the actives not
/// managed by plan mode, deduped in order.
fn normal_mode_tools(active: &[String]) -> Vec<String> {
    let managed: Vec<&str> = PLAN_MODE_TOOLS
        .iter()
        .chain(NORMAL_MODE_TOOLS.iter())
        .copied()
        .collect();
    let mut out: Vec<String> = NORMAL_MODE_TOOLS.iter().map(|t| (*t).to_string()).collect();
    for n in active.iter().filter(|n| !managed.contains(&n.as_str())) {
        out.push(n.clone());
    }
    unique_tool_names(out)
}

/// `enablePlanModeTools` (index.ts): snapshot once, filter.
fn enable_plan_mode_tools(st: &mut PlanState, pi: &Pi) {
    if st.tools_before_plan_mode.is_none() {
        st.tools_before_plan_mode = Some(pi.get_active_tools());
    }
    let before = st.tools_before_plan_mode.clone().unwrap_or_default();
    pi.set_active_tools(&plan_mode_tools(&before));
}

/// `restoreNormalModeTools` (index.ts).
fn restore_normal_mode_tools(st: &mut PlanState, pi: &Pi) {
    let names = match st.tools_before_plan_mode.clone() {
        Some(t) => t,
        None => normal_mode_tools(&pi.get_active_tools()),
    };
    pi.set_active_tools(&names);
    st.tools_before_plan_mode = None;
}

/// `persistState` (index.ts): the `plan-mode` custom entry.
fn persist_state(st: &PlanState, pi: &Pi) {
    let mut data = json!({
        "enabled": st.enabled,
        "todos": serde_json::to_value(&st.todos).unwrap_or(json!([])),
        "executing": st.executing,
    });
    if let Some(tb) = &st.tools_before_plan_mode {
        data["toolsBeforePlanMode"] = json!(tb);
    }
    pi.append_entry("plan-mode", data);
}

/// `updateStatus` (index.ts): the footer status + the todo widget.
/// The original's `theme.fg`/`strikethrough` calls are identity here
/// (the pi-rust TUI has no theme channels over the ABI — the
/// documented cosmetic delta).
fn update_status(ctx: &ExtensionContext, st: &PlanState) {
    if st.executing && !st.todos.is_empty() {
        let completed = st.todos.iter().filter(|t| t.completed).count();
        ctx.ui.set_status(
            "plan-mode",
            Some(&format!("📋 {completed}/{}", st.todos.len())),
        );
    } else if st.enabled {
        ctx.ui.set_status("plan-mode", Some("⏸ plan"));
    } else {
        ctx.ui.set_status("plan-mode", None);
    }

    if st.executing && !st.todos.is_empty() {
        let lines: Vec<String> = st
            .todos
            .iter()
            .map(|t| {
                let text = if t.text.chars().count() > 60 {
                    format!("{}...", t.text.chars().take(57).collect::<String>())
                } else {
                    t.text.clone()
                };
                if t.completed {
                    format!("☑ {text}")
                } else {
                    format!("☐ {text}")
                }
            })
            .collect();
        ctx.ui.set_widget("plan-todos", Some(&lines));
    } else {
        ctx.ui.set_widget("plan-todos", None);
    }
}

/// `togglePlanMode` (index.ts).
fn toggle_plan_mode(state: &Arc<Mutex<PlanState>>, ctx: &ExtensionContext, pi: &Pi) {
    let mut st = state.lock().unwrap();
    st.enabled = !st.enabled;
    st.executing = false;
    st.todos.clear();
    if st.enabled {
        enable_plan_mode_tools(&mut st, pi);
        ctx.ui
            .notify("Plan mode enabled. Built-in write tools disabled.", None);
    } else {
        restore_normal_mode_tools(&mut st, pi);
        ctx.ui
            .notify("Plan mode disabled. Full access restored.", None);
    }
    update_status(ctx, &st);
    persist_state(&st, pi);
}

/// A custom-message card over `pi.send_message` (the upstream
/// `sendMessage({customType, content, display}, {deliverAs,
/// triggerTurn})` pair — one options object, upstream style).
fn send_custom_card(pi: &Pi, card: &Value, deliver_as: &str, trigger_turn: bool) {
    let content = card
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    pi.send_message(
        MessageContent::Text(content),
        SendUserMessageOptions {
            deliver_as: Some(deliver_as.to_string()),
            expand_prompt_templates: None,
            trigger_turn: trigger_turn.then_some(true),
            custom_type: card
                .get("customType")
                .and_then(Value::as_str)
                .map(str::to_string),
            display: card.get("display").and_then(Value::as_bool),
        },
    );
}

/// The `todos` command body (index.ts).
fn todos_command(state: &Arc<Mutex<PlanState>>, ctx: &ExtensionContext) {
    let st = state.lock().unwrap();
    if st.todos.is_empty() {
        ctx.ui.notify(
            "No todos. Create a plan first with /plan",
            Some(NotifyKind::Info),
        );
        return;
    }
    let list = st
        .todos
        .iter()
        .enumerate()
        .map(|(i, t)| {
            format!(
                "{}. {} {}",
                i + 1,
                if t.completed { "✓" } else { "○" },
                t.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    ctx.ui
        .notify(&format!("Plan Progress:\n{list}"), Some(NotifyKind::Info));
}

// =====================================================================
// the Extension impl
// =====================================================================

impl Extension for PlanMode {
    /// The event subscriptions (upstream's `pi.on(…)` calls — the
    /// original's `"context"` maps to the pi-rust core's live
    /// `context_with_system` event, the same filter).
    fn events(&self) -> Vec<&'static str> {
        vec![
            "tool_call",
            "context_with_system",
            "before_agent_start",
            "turn_end",
            "agent_end",
            "session_start",
        ]
    }

    fn init(&mut self, pi: &mut Pi) {
        let state = self.state.clone();
        pi.register_flag(
            Flag::new("plan", FlagKind::Boolean)
                .with_description("Start in plan mode (read-only exploration)")
                .with_default(json!(false)),
        );
        pi.register_command(
            Command::new("plan", {
                let state = state.clone();
                move |_args: String, ctx: &ExtensionContext, pi: &Pi| {
                    let state = state.clone();
                    Box::pin(async move {
                        toggle_plan_mode(&state, ctx, pi);
                        None
                    })
                }
            })
            .with_description("Toggle plan mode (read-only exploration)"),
        );
        pi.register_command(
            Command::new("todos", {
                let state = state.clone();
                move |_args: String, ctx: &ExtensionContext, _pi: &Pi| {
                    let state = state.clone();
                    Box::pin(async move {
                        todos_command(&state, ctx);
                        None
                    })
                }
            })
            .with_description("Show current plan todo list"),
        );
        pi.register_shortcut(
            Shortcut::new("ctrl+alt+p", {
                let state = state.clone();
                move |ctx: &ExtensionContext, pi: &Pi| {
                    let state = state.clone();
                    Box::pin(async move {
                        toggle_plan_mode(&state, ctx, pi);
                    })
                }
            })
            .with_description("Toggle plan mode"),
        );
    }

    // ------------------------------------------------------------------
    // the bash allowlist (index.ts `tool_call`)
    // ------------------------------------------------------------------

    fn on_tool_call(
        &self,
        _pi: &Pi,
        event: &ToolCallEvent,
        _ctx: &ExtensionContext,
    ) -> Option<ToolCallEventResult> {
        let st = self.state.lock().unwrap();
        if !st.enabled || event.tool_name != "bash" {
            return None;
        }
        let command = event.input.get("command").and_then(Value::as_str)?;
        if !patterns::is_safe_command(command) {
            Some(ToolCallEventResult {
                block: Some(true),
                reason: Some(format!(
                    "Plan mode: command blocked (not allowlisted). Use /plan to disable plan mode first.\nCommand: {command}"
                )),
                terminate: None,
            })
        } else {
            None
        }
    }

    // ------------------------------------------------------------------
    // the stale-context filter (index.ts `context` — the pi-rust core
    // emits `context_with_system`, the live event: same filter, same
    // semantics, the returned conversation is used as-is)
    // ------------------------------------------------------------------

    fn on_context_with_system(
        &self,
        _pi: &Pi,
        event: &ContextWithSystemEvent,
        _ctx: &ExtensionContext,
    ) -> Option<Vec<AgentMessage>> {
        {
            let st = self.state.lock().unwrap();
            if st.enabled {
                return None;
            }
        }
        let filtered = event
            .messages
            .iter()
            .filter(|m| match m {
                AgentMessage::Custom(c) => c.custom_type.as_deref() != Some("plan-mode-context"),
                AgentMessage::User(u) => !contains_plan_marker(&u.content),
                _ => true,
            })
            .cloned()
            .collect();
        Some(filtered)
    }

    // ------------------------------------------------------------------
    // the plan/execution context injection (index.ts
    // `before_agent_start`)
    // ------------------------------------------------------------------

    fn on_before_agent_start(
        &self,
        _pi: &Pi,
        event: &BeforeAgentStartEvent,
        _ctx: &ExtensionContext,
    ) -> Option<BeforeAgentStartResult> {
        if event.message_type.as_deref() != Some("user") {
            return None;
        }
        let st = self.state.lock().unwrap();
        if st.enabled {
            return Some(BeforeAgentStartResult {
                messages: Some(vec![json!({
                    "customType": "plan-mode-context",
                    "content": PLAN_MODE_CONTEXT,
                    "display": false,
                })]),
                system_prompt: None,
                sections: None,
            });
        }
        if st.executing && !st.todos.is_empty() {
            let todo_list = st
                .todos
                .iter()
                .filter(|t| !t.completed)
                .map(|t| format!("{}. {}", t.step, t.text))
                .collect::<Vec<_>>()
                .join("\n");
            return Some(BeforeAgentStartResult {
                messages: Some(vec![json!({
                    "customType": "plan-execution-context",
                    "content": format!("[EXECUTING PLAN - Full tool access enabled]\n\nRemaining steps:\n{todo_list}\n\nExecute each step in order.\nAfter completing a step, include a [DONE:n] tag in your response."),
                    "display": false,
                })]),
                system_prompt: None,
                sections: None,
            });
        }
        None
    }

    // ------------------------------------------------------------------
    // the per-turn progress tracking (index.ts `turn_end`)
    // ------------------------------------------------------------------

    fn on_turn_end(&self, _pi: &Pi, event: &TurnEndEvent, ctx: &ExtensionContext) {
        let mut st = self.state.lock().unwrap();
        if !st.executing || st.todos.is_empty() {
            return;
        }
        let Some(text) = event.message.as_ref().and_then(assistant_text) else {
            return;
        };
        patterns::mark_completed_steps(&text, &mut st.todos);
        // Always refresh: cheap, keeps the widget consistent even when
        // nothing matched.
        update_status(ctx, &st);
        persist_state(&st, _pi);
    }

    // ------------------------------------------------------------------
    // the plan completion + the plan-mode UI (index.ts `agent_end`)
    // ------------------------------------------------------------------

    fn on_agent_end(&self, pi: &Pi, event: &AgentEndEvent, ctx: &ExtensionContext) {
        if self.agent_end_executing(pi, event, ctx) {
            return;
        }
        self.agent_end_plan(pi, event, ctx);
    }

    // ------------------------------------------------------------------
    // the session-start restore (index.ts `session_start`): the
    // `--plan` flag, the last `plan-mode` entry, and the resume
    // re-scan of the messages after the last `plan-mode-execute`
    // marker.
    // ------------------------------------------------------------------

    fn on_session_start(&self, pi: &Pi, event: &SessionStartEvent, ctx: &ExtensionContext) {
        self.session_start_restore(pi, event, ctx);
    }
}

impl PlanMode {
    /// The `agent_end` execution branch (index.ts): the fallback
    /// whole-plan completion + the `plan-complete` card. Returns
    /// `true` when the run ended in the executing branch (the handler
    /// stops there).
    fn agent_end_executing(&self, pi: &Pi, event: &AgentEndEvent, ctx: &ExtensionContext) -> bool {
        let mut st = self.state.lock().unwrap();
        if !st.executing || st.todos.is_empty() {
            return false;
        }
        // Fallback: the model wrapped up without [DONE:n] tags
        // ("All steps complete").
        if let Some(text) = event.messages.iter().rev().find_map(assistant_text) {
            if patterns::all_steps_complete(&text) {
                for t in st.todos.iter_mut() {
                    t.completed = true;
                }
            }
        }
        if st.todos.iter().all(|t| t.completed) {
            let completed_list = st
                .todos
                .iter()
                .map(|t| format!("~~{}~~", t.text))
                .collect::<Vec<_>>()
                .join("\n");
            let content = format!("**Plan Complete!** ✓\n\n{completed_list}");
            pi.send_message(
                MessageContent::Text(content),
                SendUserMessageOptions {
                    deliver_as: Some("nextTurn".to_string()),
                    expand_prompt_templates: None,
                    // nextTurn: delivered with the next user prompt instead of
                    // triggering an extra (expensive, reasoning-max) LLM turn
                    // to acknowledge the card.
                    trigger_turn: None,
                    custom_type: Some("plan-complete".to_string()),
                    display: Some(true),
                },
            );
            st.executing = false;
            st.todos.clear();
            update_status(ctx, &st);
            persist_state(&st, pi); // Save cleared state so resume doesn't restore old execution mode
        }
        true
    }

    /// The `agent_end` plan branch (index.ts): extract the todos from
    /// the last assistant message, then the `select` dialog —
    /// execute / stay / refine. Headless (`!hasUI`) never reaches the
    /// dialog (upstream `!ctx.hasUI` early return).
    fn agent_end_plan(&self, pi: &Pi, event: &AgentEndEvent, ctx: &ExtensionContext) {
        {
            let st = self.state.lock().unwrap();
            if !st.enabled || !ctx.has_ui {
                return;
            }
        }
        let last_text = event.messages.iter().rev().find_map(assistant_text);
        let card: Value = {
            let mut st = self.state.lock().unwrap();
            if let Some(text) = &last_text {
                let extracted = patterns::extract_todo_items(text);
                if !extracted.is_empty() {
                    st.todos = extracted;
                }
            }
            if st.todos.is_empty() {
                return;
            }
            persist_state(&st, pi);
            let todo_list_text = st
                .todos
                .iter()
                .enumerate()
                .map(|(i, t)| format!("{}. ☐ {}", i + 1, t.text))
                .collect::<Vec<_>>()
                .join("\n");
            json!({
                "customType": "plan-todo-list",
                "content": format!("**Plan Steps ({}):**\n\n{todo_list_text}", st.todos.len()),
                "display": true,
            })
        };
        let choice = block_on(ctx.ui.select(
            "Plan mode - what next?",
            &[
                "Execute the plan (track progress)".to_string(),
                "Stay in plan mode".to_string(),
                "Refine the plan".to_string(),
            ],
            &UiDialogOptions::default(),
        ));
        match choice.as_deref() {
            Some(c) if c.starts_with("Execute") => {
                let first = {
                    let mut st = self.state.lock().unwrap();
                    match st.todos.first() {
                        Some(first) => {
                            let first_text = first.text.clone();
                            st.enabled = false;
                            st.executing = true;
                            restore_normal_mode_tools(&mut st, pi);
                            update_status(ctx, &st);
                            persist_state(&st, pi);
                            let remaining = st
                                .todos
                                .iter()
                                .map(|t| format!("{}. {}", t.step, t.text))
                                .collect::<Vec<_>>()
                                .join("\n");
                            Some((first_text, remaining))
                        }
                        None => None,
                    }
                };
                let Some((first_text, remaining)) = first else {
                    return;
                };
                let exec_message = format!(
                    "Execute the plan.\n\nRemaining steps:\n{remaining}\n\nStart with: {first_text}\nAfter completing a step, include a [DONE:n] tag in your response."
                );
                send_custom_card(pi, &card, "followUp", false);
                pi.send_message(
                    MessageContent::Text(exec_message),
                    SendUserMessageOptions {
                        deliver_as: Some("followUp".to_string()),
                        expand_prompt_templates: None,
                        trigger_turn: Some(true),
                        custom_type: Some("plan-mode-execute".to_string()),
                        display: Some(true),
                    },
                );
            }
            Some("Refine the plan") => {
                let refinement = block_on(ctx.ui.editor("Refine the plan:", Some("")));
                if let Some(r) = refinement {
                    let r = r.trim().to_string();
                    if !r.is_empty() {
                        send_custom_card(pi, &card, "followUp", false);
                        pi.send_user_message(
                            MessageContent::Text(r),
                            Some(SendUserMessageOptions {
                                deliver_as: Some("followUp".to_string()),
                                expand_prompt_templates: None,
                                trigger_turn: None,
                                custom_type: None,
                                display: None,
                            }),
                        );
                    }
                }
            }
            // "Stay in plan mode" / dismissed: nothing (upstream).
            _ => {}
        }
    }

    /// The session-start restore (index.ts `session_start`): the
    /// `--plan` flag, the last `plan-mode` entry, and the resume
    /// re-scan of the messages after the last `plan-mode-execute`
    /// marker.
    fn session_start_restore(&self, pi: &Pi, event: &SessionStartEvent, ctx: &ExtensionContext) {
        // The upstream factory scope is FRESH per `init`; the pi-rust
        // extension instance is long-lived, so start from the defaults
        // and re-derive — the same observable state.
        let mut st = {
            let mut g = self.state.lock().unwrap();
            *g = PlanState::default();
            g
        };
        if pi.get_flag("plan") == Some(json!(true)) {
            st.enabled = true;
        }
        let entries = event.entries.as_deref().unwrap_or_default();
        // Restore persisted state (the last `plan-mode` custom entry).
        let plan_entry = entries.iter().rev().find(|e| {
            e.get("type").and_then(Value::as_str) == Some("custom")
                && e.get("customType").and_then(Value::as_str) == Some("plan-mode")
        });
        if let Some(data) = plan_entry.and_then(|e| e.get("data")) {
            if let Some(b) = data.get("enabled").and_then(Value::as_bool) {
                st.enabled = b;
            }
            if let Some(arr) = data.get("todos").and_then(Value::as_array) {
                st.todos = arr
                    .iter()
                    .filter_map(|t| {
                        Some(patterns::TodoItem {
                            step: t.get("step")?.as_u64()? as usize,
                            text: t.get("text")?.as_str()?.to_string(),
                            completed: t.get("completed").and_then(Value::as_bool).unwrap_or(false),
                        })
                    })
                    .collect();
            }
            if let Some(b) = data.get("executing").and_then(Value::as_bool) {
                st.executing = b;
            }
            if let Some(arr) = data.get("toolsBeforePlanMode").and_then(Value::as_array) {
                st.tools_before_plan_mode = Some(
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                );
            }
        }
        // On resume: re-scan messages to rebuild completion state.
        // Only scan messages AFTER the last "plan-mode-execute" to
        // avoid picking up [DONE:n] from previous plans.
        if plan_entry.is_some() && st.executing && !st.todos.is_empty() {
            let mut execute_index: Option<usize> = None;
            for (i, e) in entries.iter().enumerate().rev() {
                if e.get("customType").and_then(Value::as_str) == Some("plan-mode-execute") {
                    execute_index = Some(i);
                    break;
                }
            }
            let start = execute_index.map(|i| i + 1).unwrap_or(0);
            let all_text = entries
                .iter()
                .skip(start)
                .filter(|e| e.get("type").and_then(Value::as_str) == Some("message"))
                .filter_map(|e| e.get("message"))
                .filter_map(assistant_text_entry)
                .collect::<Vec<_>>()
                .join("\n");
            patterns::mark_completed_steps(&all_text, &mut st.todos);
        }
        if st.enabled {
            enable_plan_mode_tools(&mut st, pi);
        }
        update_status(ctx, &st);
    }
}

// =====================================================================
// the cdylib entry (the ABI symbol, ADR 0006)
// =====================================================================

/// The ABI entry (v1).
///
/// # Safety
/// The host must pass a NULL or valid `PiCoreApi` it keeps valid for the
/// init call (the `pi_ext::core::init` contract).
#[no_mangle]
pub unsafe extern "C" fn pi_ext_core_init_v1(api: *const pi_ext::core::PiCoreApi) -> i32 {
    debug_assert_eq!(pi_ext::core::PI_EXT_CORE_API_VERSION, 1);
    // SAFETY: the caller's contract (see the `# Safety` section).
    pi_ext::core::init(api, PlanMode::new())
}

// =====================================================================
// unit tests: the upstream plan-mode-extension.test.ts flow matrix
// (state transitions over a scripted Pi stand-in)
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use pi_ext::pi::NullTransport;

    #[test]
    fn tool_lists() {
        // getPlanModeTools: the non-disabled actives come first, then
        // the plan tools (deduped in order).
        assert_eq!(
            plan_mode_tools(&["read".into(), "bash".into(), "edit".into(), "write".into()]),
            vec!["read", "bash", "grep", "find", "ls", "questionnaire"]
        );
        assert_eq!(
            plan_mode_tools(&["custom-tool".into(), "read".into()]),
            vec![
                "custom-tool",
                "read",
                "bash",
                "grep",
                "find",
                "ls",
                "questionnaire"
            ]
        );
        // getNormalModeTools: the normal tools first, then the
        // unmanaged actives.
        assert_eq!(
            normal_mode_tools(&[
                "read".into(),
                "bash".into(),
                "grep".into(),
                "custom-tool".into()
            ]),
            vec!["read", "bash", "edit", "write", "custom-tool"]
        );
    }

    #[test]
    fn toggle_round_trip_state() {
        let state = Arc::new(Mutex::new(PlanState::default()));
        let ctx = ExtensionContext::default();
        let pi = Pi::new(ExtensionContext::default(), Box::new(NullTransport));
        // enable: the tools snapshot + the plan-mode set.
        toggle_plan_mode(&state, &ctx, &pi);
        let st = state.lock().unwrap();
        assert!(st.enabled);
        assert!(!st.executing);
        assert!(st.todos.is_empty());
        assert!(st.tools_before_plan_mode.is_some());
        drop(st);
        // disable: the snapshot restored, cleared.
        toggle_plan_mode(&state, &ctx, &pi);
        let st = state.lock().unwrap();
        assert!(!st.enabled);
        assert!(st.tools_before_plan_mode.is_none());
    }

    #[test]
    fn context_filter_drops_stale_plan_context() {
        let ext = PlanMode::new();
        let pi = Pi::new(ExtensionContext::default(), Box::new(NullTransport));
        let ctx = ExtensionContext::default();
        // Plan mode ON: no filter.
        let event = ContextWithSystemEvent {
            kind: "context_with_system".into(),
            messages: vec![
                AgentMessage::Custom(pi_ext::wire::CustomMessage {
                    content: MessageContent::Text("[PLAN MODE ACTIVE]".into()),
                    custom_type: Some("plan-mode-context".into()),
                    display: None,
                    details: None,
                    timestamp: None,
                }),
                AgentMessage::User(pi_ext::wire::UserMessage {
                    content: MessageContent::Text("hello".into()),
                    timestamp: None,
                }),
            ],
        };
        {
            let mut g = ext.state.lock().unwrap();
            g.enabled = true;
        }
        assert!(ext.on_context_with_system(&pi, &event, &ctx).is_none());
        // Plan mode OFF: the plan-mode-context custom message and the
        // `[PLAN MODE ACTIVE]` user message are dropped.
        {
            let mut g = ext.state.lock().unwrap();
            g.enabled = false;
        }
        let out = ext.on_context_with_system(&pi, &event, &ctx).unwrap();
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], AgentMessage::User(_)));
    }

    #[test]
    fn execution_injection_lists_remaining_steps() {
        let ext = PlanMode::new();
        {
            let mut g = ext.state.lock().unwrap();
            g.executing = true;
            g.todos = vec![
                patterns::TodoItem {
                    step: 1,
                    text: "First".into(),
                    completed: true,
                },
                patterns::TodoItem {
                    step: 2,
                    text: "Second".into(),
                    completed: false,
                },
            ];
        }
        let event = BeforeAgentStartEvent {
            kind: "before_agent_start".into(),
            message_type: Some("user".into()),
            prompt: Some("go".into()),
            images: None,
            message: None,
            system_prompt: None,
            system_prompt_options: None,
        };
        let Some(res) = ext.on_before_agent_start(
            &Pi::new(ExtensionContext::default(), Box::new(NullTransport)),
            &event,
            &ExtensionContext::default(),
        ) else {
            panic!("expected the execution context injection");
        };
        let msg = &res.messages.as_ref().unwrap()[0];
        assert_eq!(msg["customType"], "plan-execution-context");
        let content = msg["content"].as_str().unwrap();
        assert!(content.contains("[EXECUTING PLAN - Full tool access enabled]"));
        assert!(content.contains("2. Second"));
        assert!(!content.contains("1. First")); // completed steps stay out
    }

    #[test]
    fn custom_trigger_run_skips_injection() {
        let ext = PlanMode::new();
        {
            let mut g = ext.state.lock().unwrap();
            g.enabled = true;
        }
        let event = BeforeAgentStartEvent {
            kind: "before_agent_start".into(),
            message_type: Some("custom".into()),
            prompt: None,
            images: None,
            message: Some(json!({"role": "custom", "customType": "plan-mode-execute",
                "content": [{"type": "text", "text": "Execute the plan."}]})),
            system_prompt: None,
            system_prompt_options: None,
        };
        assert!(ext
            .on_before_agent_start(
                &Pi::new(ExtensionContext::default(), Box::new(NullTransport)),
                &event,
                &ExtensionContext::default(),
            )
            .is_none());
    }

    #[test]
    fn before_agent_start_user_injection_plan_mode() {
        let ext = PlanMode::new();
        {
            let mut g = ext.state.lock().unwrap();
            g.enabled = true;
        }
        let event = BeforeAgentStartEvent {
            kind: "before_agent_start".into(),
            message_type: Some("user".into()),
            prompt: Some("plan something".into()),
            images: None,
            message: None,
            system_prompt: None,
            system_prompt_options: None,
        };
        let Some(res) = ext.on_before_agent_start(
            &Pi::new(ExtensionContext::default(), Box::new(NullTransport)),
            &event,
            &ExtensionContext::default(),
        ) else {
            panic!("expected the plan-mode context injection");
        };
        let msg = &res.messages.as_ref().unwrap()[0];
        assert_eq!(msg["customType"], "plan-mode-context");
        assert_eq!(msg["display"], false);
        assert!(msg["content"]
            .as_str()
            .unwrap()
            .starts_with("[PLAN MODE ACTIVE]"));
    }
}
