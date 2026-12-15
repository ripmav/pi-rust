use serde_json::{json, Value};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;

use crate::client::Decision;
use crate::model::{AssistantTurn, FakeDriver, ModelDriver, StreamDelta};
use crate::provider::ProviderDriver;
use crate::session::{now_ms, Session};
use crate::tools;

/// Base system prompt for v0 fake-model runs.

/// A queued user turn: scenario input ("rpc") or a sidecar `user_message` ("extension").
pub struct QueuedUser {
    pub text: String,
    pub source: &'static str,
    pub steps: Vec<Value>,
    /// (mime, base64) `--image` attachments (S8).
    pub images: Vec<(String, String)>,
    /// WP-704: the fake driver's compaction summary (scenario `compact_summary`).
    pub compact_summary: String,
    /// WP-1216: a run triggered by a custom message (the core-ext
    /// `sendMessage` with `triggerTurn` — the plan-mode execute path).
    /// The custom message is already persisted to the session (it is in
    /// the transcript); instead of a user message it is the trigger, and
    /// the run's `before_agent_start` carries `messageType: "custom"` +
    /// the message (a handler that gates on `messageType === "user"`
    /// skips it — the context of the last prompt is already in the
    /// conversation).
    pub custom_trigger: Option<Value>,
}

pub enum Item {
    User(QueuedUser),
    /// E5S5 slice 1: a manual `/compact [instructions]`. WP10/E5S3: the
    /// optional reply carries the outcome back to the RPC `compact`
    /// handler (None = the TUI fire-and-forget path).
    Compact(
        Option<String>,
        Option<tokio::sync::oneshot::Sender<Result<Value, String>>>,
    ),
    /// WP10/E5S3: the RPC `clear_queue` — the agent loop is the single
    /// queue consumer, so the drain (and the reply with the dropped
    /// message texts) happens here, not in the RPC loop.
    ClearQueue(tokio::sync::oneshot::Sender<Vec<String>>),
    End,
}

type Ack = Option<tokio::sync::oneshot::Sender<()>>;

#[derive(Clone)]
pub struct EventLog {
    tx: Option<mpsc::UnboundedSender<(Value, Ack)>>,
    /// Lossless in-process event stream (TUI): a lagging broadcast receiver
    /// silently drops events — under load that loses extension statuses
    /// (CI macOS found it). mpsc: the single TUI consumer never loses one.
    sub: mpsc::UnboundedSender<Value>,
    sub_rx: std::sync::Arc<std::sync::Mutex<Option<mpsc::UnboundedReceiver<Value>>>>,
    /// E5S5 slice 1: the captured in-process TUI events (the test seam).
    pub tui_capture: Option<std::sync::Arc<std::sync::Mutex<Vec<Value>>>>,
}

impl EventLog {
    /// `headless` = NDJSON on stdout (the core output contract for
    /// --scenario/--prompt/--list-sessions runs); the TUI renders in-process
    /// instead and passes `false`.
    pub fn start(headless: bool) -> Self {
        let (sub, sub_rx) = mpsc::unbounded_channel::<Value>();
        let tx = if headless {
            let (tx, mut rx) = mpsc::unbounded_channel::<(Value, Ack)>();
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let mut out = tokio::io::BufWriter::new(tokio::io::stdout());
                while let Some((v, ack)) = rx.recv().await {
                    let _ = out
                        .write_all(format!("{}\n", v.to_string().trim_end()).as_bytes())
                        .await;
                    let _ = out.flush().await;
                    if let Some(a) = ack {
                        let _ = a.send(());
                    }
                }
            });
            Some(tx)
        } else {
            None
        };
        Self {
            tx,
            sub,
            sub_rx: std::sync::Arc::new(std::sync::Mutex::new(Some(sub_rx))),
            tui_capture: None,
        }
    }

    /// E5S5 slice 1: the captured TUI events (the test seam).
    #[cfg(test)]
    pub fn tui_events(&self) -> Vec<Value> {
        self.tui_capture
            .as_ref()
            .map(|c| c.lock().unwrap().clone())
            .unwrap_or_default()
    }

    /// Subscribe to the in-process event stream (TUI, exactly once).
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<Value> {
        self.sub_rx
            .lock()
            .unwrap()
            .take()
            .expect("the TUI event stream is subscribed exactly once")
    }

    /// TUI-only event (in-process broadcast only — never on the headless
    /// NDJSON stdout, so the machine output contract stays unchanged).
    pub fn emit_tui(&self, v: Value) {
        if let Some(c) = &self.tui_capture {
            c.lock().unwrap().push(v.clone());
        }
        let _ = self.sub.send(v);
    }

    pub fn emit(&self, v: Value) {
        if let Some(tx) = &self.tx {
            let _ = tx.send((v.clone(), None));
        }
        let _ = self.sub.send(v);
    }

    /// Emits and (headless) waits until the line is written and flushed (the
    /// final transcript line must reach stdout before the core exits).
    pub async fn emit_final(&self, v: Value) {
        if let Some(tx) = &self.tx {
            let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
            if tx.send((v.clone(), Some(ack_tx))).is_ok() {
                let _ = ack_rx.await;
            }
        }
        let _ = self.sub.send(v);
    }

    /// One line per decision event: name + request + response.
    pub fn decision(&self, name: &str, req: &Value, resp: &Value) {
        self.emit(json!({"kind":"decision","name":name,"request":req,"response":resp}));
    }
}

/// Shared state of the agent loop and the sidecar-event processor.
/// WP-610: one-shot stdout variants (upstream print-mode parity).
/// `Ndjson` is the default core contract (kind events on stdout);
/// `Text` writes only the final assistant text; `Json` writes the
/// upstream-shaped AgentSessionEvent stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutputMode {
    Ndjson,
    Text,
    Json,
    /// WP-802: upstream `--mode rpc` surface (stdin JSONL command loop).
    Rpc,
}

pub struct Core {
    /// WP-1207: the N-peer bridge runtime (sidecar + N Rust extension
    /// peers) — the agent loop talks to the runtime (fan-out + decision
    /// combination), not to the individual clients.
    pub rt: Arc<crate::bridge::BridgeRuntime>,
    /// WP-610: the one-shot stdout variant (headless only).
    pub out_mode: OutputMode,
    /// WP-610: Text mode — the last assistant text of the run.
    pub text_final: Arc<Mutex<Option<String>>>,
    /// WP-610: Json mode — upstream-shaped event lines to stdout.
    pub json_tx: Option<mpsc::UnboundedSender<(String, Option<tokio::sync::oneshot::Sender<()>>)>>,
    pub session: Arc<Session>,
    /// WP-701: the core-native models.json (core-native providers);
    /// empty when the file is missing or malformed (the run continues with
    /// the bundled catalog).
    pub models_json: Arc<crate::models_json::ModelsJson>,
    /// E4S1/WP-1501: the provider plugins (bundled + user dirs); their models
    /// join the registry and their streams route through the vtable (never
    /// the bridge). Empty set = no plugin dirs.
    pub plugins: Arc<crate::provider::plugin::PluginSet>,
    /// WP-1401/E3S1: the effective model registry, LAZILY built on first
    /// use (see [`Core::registry`] — the bundled catalog is ~1.1 MB JSON / a
    /// few MB of heap; parsing it at startup would inflate idle RSS past
    /// the WP-905 bench baseline).
    pub registry_slot: Arc<std::sync::OnceLock<Arc<crate::registry::ModelRegistry>>>,
    /// WP-801: skills discovered at startup (system-prompt section + /skill: expansion).
    pub skills: Arc<Vec<crate::skills::Skill>>,
    pub log: EventLog,
    pub fail: Arc<Mutex<Option<String>>>, // first fatal scenario error
    pub model: Arc<Mutex<(Value, Option<String>)>>, // (active model, thinking level)
    pub msg_tx: mpsc::UnboundedSender<Item>,
    pub done: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// Live provider driver (None = scripted fake driver per scenario run).
    /// Mutex: runtime setModel (WP-406) swaps it between turns.
    pub provider: Arc<Mutex<Option<ProviderDriver>>>,
    /// Agent dir for runtime credential re-resolution (WP-406).
    pub agent_dir: Arc<std::path::PathBuf>,
    /// Cumulative token usage / cost for --print-usage (WP-407).
    pub usage_total: Arc<Mutex<crate::model::Usage>>,
    /// WP-802 + E5S5 bug round 2: true from prompt ACCEPTANCE (the RPC
    /// `prompt` handler, the TUI submit, the extension/core-ext sends) until
    /// the run settles — the rpc `prompt` busy guard AND the session-swap
    /// guard (session_swap_blocked) both read it; agent_task is the single
    /// clear point, the senders clear it if the send fails (dead loop).
    pub run_active: Arc<std::sync::atomic::AtomicBool>,
    pub cost_total: Arc<Mutex<f64>>,
    /// TUI mode (WP-604): blocking ui dialogs are forwarded to the TUI
    /// instead of answering with the upstream defaults.
    pub tui: bool,
    /// WP-1102: the resolved project-trust value (shared startup state for
    /// the project-gated loads — D8 skills now, WP-1103 settings/mcp next).
    /// WP-1103 reads it; allow until then (dead-code gate).
    #[allow(dead_code)]
    pub project_trusted: bool,
    /// E3S3/WP-1403: the core's MCP host — the configured servers (agent-dir
    /// `mcp.json` + the trusted project `.pi/mcp.json`, `config::merge_project_mcp`)
    /// are connected and driven by the core itself (D13, final form E3S5 —
    /// the sidecar hosts no MCP servers): upstream naming and schemas,
    /// `direct`-exposure tools declared to the model, calls executed
    /// natively (no `extension_tool_call` hop). `oauth`/`auth` servers are
    /// skipped with a warning (D17).
    pub mcp: Arc<crate::mcp::McpHost>,
    /// Dialog requests for the TUI (WP-604); headless keeps it unconnected.
    pub ui_tx: mpsc::UnboundedSender<Value>,
    /// WP-702: drain barrier for event_task — `sync_tool_set` sends a ping
    /// and waits; the ping is answered only after every sidecar line that
    /// reached the event channel earlier (in particular a `tools_changed`
    /// emitted while the MCP extension's `tool_call` handler waited for a
    /// server) has been applied.
    pub tools_sync_tx: mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
    /// WP-704: the scenario `compact` override (window, reserve, keep) — the
    /// fake model has no catalog contextWindow, so without the override the
    /// auto trigger stays off for it.
    pub compact_override: Option<(u64, u64, u64)>,
    /// E5S21: the settings `compaction` knobs (enabled, reserveTokens,
    /// keepRecentTokens) — consumed by `compaction_settings` (a scenario
    /// `compact` override still wins over it).
    pub compaction_settings: Option<crate::config::CompactionSettings>,
    /// E5S13 bug round 1: the resolved retry + cache-warming wire state
    /// (the MERGED settings — agent dir + trusted project — via
    /// `provider::wire_policy`), resolved once at startup and carried into
    /// every driver build (startup + the runtime model swaps).
    pub wire_policy: crate::provider::WirePolicy,
    /// E5S21: the settings `shellPath` (already `~`-expanded) for the bash
    /// tool.
    pub shell_path: Option<String>,
    /// E5S17: the settings `codemode` (mode/inlineBudget) — the inlineBudget
    /// limits the codemode description's tool declarations (`merged_tool_defs`).
    pub codemode_settings: Option<crate::config::CodemodeSettings>,
    /// WP-1216: the core extension's active tool override (the
    /// `set_active_tools` v1 slot, now honored): `Some(names)` = filter
    /// the merged tool definitions by these names (`merged_tool_defs`);
    /// `None` = no override. Names the core doesn't know are dropped
    /// from the declarations (they simply match nothing).
    pub active_tools: Mutex<Option<Vec<String>>>,
    /// E5S12 slice B (`--system-prompt`): the raw CLI value — an existing
    /// file path resolves to its contents, else the literal text (upstream
    /// `resolvePromptInput`). `Some` REPLACES the SYSTEM.md discovery.
    pub system_prompt_override: Option<String>,
    /// E5S12 slice B (`--append-system-prompt`, repeatable): the raw CLI
    /// values — each resolved like [`Self::system_prompt_override`],
    /// joined "\n\n" (upstream agent-session.ts). Non-empty REPLACES the
    /// APPEND_SYSTEM.md discovery.
    pub append_system_prompt: Vec<String>,
    /// E5S12 slice B (`-nc/--no-context-files`): skip the AGENTS.md /
    /// CLAUDE.md discovery (upstream `noContextFiles`).
    pub no_context_files: bool,
    /// E5S4 part 2: the startup tool selection (`defaultTools` setting +
    /// `--tools`/`--exclude-tools`/`--no-tools`/`--no-builtin-tools`,
    /// upstream sdk.ts semantics) — the DEFAULT (no core-ext override)
    /// model set in `merged_tool_defs`. The session-start reset keeps it
    /// (a new session re-applies the startup selection).
    pub tool_selection: Arc<crate::tools::ToolSelection>,
    /// E5S17 bug round 2 (Windows): the self-reference for the codemode
    /// nested-call deadline race — the spawned dispatch needs a 'static
    /// handle to the core (`Weak`: no Arc cycle, no leak). Set once right
    /// after construction (cli.rs; `minimal_core` deliberately leaves it
    /// unset — a Weak there would break `Arc::get_mut` on the test core);
    /// the upgrade always succeeds while the run is alive — the agent task
    /// holds the `Arc<Core>` for the whole run and awaits the codemode
    /// execute inside it, so the core cannot drop under a running script.
    pub self_weak: std::sync::OnceLock<std::sync::Weak<Core>>,
    /// WP10/E5S3: the RPC queue modes `(steeringMode, followUpMode)` —
    /// stored by `set_steering_mode`/`set_follow_up_mode`, reported by
    /// `get_state`. v0 delivers queued input as sequential runs (no
    /// mid-turn steering), so the modes do not change delivery yet
    /// (documented deviation).
    pub queue_modes: Arc<Mutex<(String, String)>>,
    /// WP10/E5S3: the runtime auto-compaction switch (`set_auto_compaction`,
    /// read by `get_state` and `compaction_settings`). Seeded from the
    /// settings `compaction.enabled` at startup (an explicit false starts
    /// disabled).
    pub auto_compaction: Arc<std::sync::atomic::AtomicBool>,
    /// WP10/E5S3: true while a compaction runs (`get_state.isCompacting`) —
    /// set around `run_compaction` (the single choke point for manual and
    /// automatic compaction alike).
    pub is_compacting: Arc<std::sync::atomic::AtomicBool>,
    /// WP11/E5S14: the tools the embedder registered in-process (upstream
    /// `customTools` — `sdk::AgentSession::register_tool`): `run_tool`
    /// executes them ahead of the built-ins and `merged_tool_defs` declares
    /// them to the model. Empty on every surface except the embedding SDK.
    pub custom_tools: std::sync::Mutex<Vec<crate::tools::CustomTool>>,
}

/// WP-610: Json mode — write one upstream-shaped event line.
pub(crate) fn jemit(ctx: &Core, v: Value) {
    if ctx.out_mode == OutputMode::Json || ctx.out_mode == OutputMode::Rpc {
        let _ = ctx.json_tx.as_ref().unwrap().send((v.to_string(), None));
    }
}

/// WP-610: Json mode — the streamed text delta as an upstream
/// `message_update` (the `partial` snapshot is dropped, per toJsonEvent).
fn json_delta(ctx: &Core, content_index: u32, delta: &str) {
    jemit(
        ctx,
        json!({"type":"message_update","usage":json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0}),
        "assistantMessageEvent":{"type":"text_delta","contentIndex":content_index,"delta":delta}}),
    );
}

/// True when the core may send the event: it must appear in `ready.events` and
/// in the core catalog. `context_with_system` doubles as the two-phase context
/// hook — the single upstream emitContext runs there (sidecar resolution 4), so
/// a subscription to `context` also routes through it.
fn subscribed(ctx: &Core, name: &str) -> bool {
    ctx.rt.any_subscribed(name)
        || (name == "context_with_system" && ctx.rt.any_subscribed("context"))
}

/// WP-702: wait until `event_task` has applied every sidecar line that
/// preceded the in-flight blocking command's response. The sidecar writes a
/// `tools_changed` line and the decision response in that order on one pipe, and
/// the demux delivers them in that order — but the decision response can wake
/// the agent loop before `event_task` drains the earlier event, so the tool
/// set must not be read without this barrier after a decision that may have
/// connected an MCP server (`tool_call`, `before_agent_start`).
async fn sync_tool_set(ctx: &Core) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    if ctx.tools_sync_tx.send(tx).is_ok() {
        let _ = rx.await;
    }
}

/// Response `data` of a successful decision, else the protocol default
/// (`fallback`); logs the decision event line either way.
fn decision_data(ctx: &Core, resp: Decision, name: &str, req: &Value, fallback: &Value) -> Value {
    let data = match resp {
        Decision::Response(r) if r.get("success") == Some(&json!(true)) => {
            r.get("data").cloned().unwrap_or(Value::Null)
        }
        Decision::Response(r) => {
            crate::corelog::line(&format!(
                "[core] {name} decision error: {}",
                r.get("error").and_then(Value::as_str).unwrap_or("?")
            ));
            fallback.clone()
        }
        Decision::Unavailable => fallback.clone(),
    };
    ctx.log.decision(name, req, &data);
    data
}

/// Sidecar→core event processor. Runs on its own task so a nested
/// `tool_call_request` can be answered while the agent loop awaits a decision
/// (bidirectional liveness, no head-of-line blocking).
impl Core {
    /// WP-1401/E3S1: the effective model registry — the bundled catalog
    /// merged with the core-native models.json models + provider plugin
    /// models (cost, contextWindow, input modality, set_model validation).
    /// E5S7: the models.json `modelOverrides` layer applies on top
    /// (upstream `applyModelOverride` — the topmost user-config layer),
    /// and gateway-provider ids take the models.json entry in place of a
    /// colliding bundled one (`ModelsJson::effective_registry` — E5S7 bug
    /// round 1 LOW 7, matching `owner()`'s E5S6 wire precedence).
    /// Lazily built on first use: without extras the shared bundled `Arc` is
    /// kept (no clone); the merged copy exists only when extras (or
    /// overrides) exist.
    pub fn registry(&self) -> &crate::registry::ModelRegistry {
        self.registry_slot
            .get_or_init(|| {
                let plugin_models = self.plugins.all_models();
                if self.models_json.core_models().is_empty()
                    && plugin_models.is_empty()
                    && !self.models_json.has_model_overrides()
                {
                    crate::registry::ModelRegistry::bundled_arc()
                } else {
                    Arc::new(self.models_json.effective_registry(&plugin_models))
                }
            })
            .as_ref()
    }
}

/// WP-1207: the sidecar+peers event processor. `events` carries TAGGED peer
/// events (origin peer index + the line) — the bridge runtime's per-peer
/// pumps feed it. Runs on its own task so a nested `tool_call_request` can be
/// answered while the agent loop awaits a decision (bidirectional liveness,
/// no head-of-line blocking).
pub async fn event_task(
    mut events: mpsc::UnboundedReceiver<crate::bridge::PeerEvent>,
    mut tools_sync: mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<()>>,
    ctx: Arc<Core>,
) {
    loop {
        // The events branch is listed FIRST and `biased` pins that priority:
        // a queued peer event is processed before a drain ping is answered,
        // which is what makes `sync_tool_set` a real "everything written before
        // the ping is applied" barrier (WP-702; WP-1003 relies on it for
        // `tools_activated` emitted before decision responses).
        tokio::select! {
            biased;
            wrapped = events.recv() => {
                let Some(wrapped) = wrapped else { break };
                let peer = wrapped.peer;
                let ev = wrapped.ev;
                match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                "ready" => ctx.rt.on_ready(peer, &ev),
                "extension_ui_request" => {
                    let method = ev.get("method").and_then(Value::as_str).unwrap_or("");
                    // WP-1207: remember the dialog's origin peer (the TUI
                    // answers without the tag; the reply is routed back).
                    if let Some(id) = ev.get("id").and_then(Value::as_str) {
                        ctx.rt.note_ui(id, peer);
                    }
                    if ctx.tui && matches!(method, "select" | "confirm" | "input" | "editor") {
                        // WP-604: the TUI renders the dialog and answers it over
                        // the unchanged bridge protocol.
                        if ctx.ui_tx.send(ev.clone()).is_err() {
                            ui_default(&ctx, &ev, peer); // TUI gone: fall back to defaults.
                        }
                    } else if ctx.tui {
                        // F&F UI channel: display-only, the TUI renders it.
                        let kind = match method {
                            "notify" => "notify",
                            "setStatus" => "set_status",
                            "setTitle" => "set_title",
                            "set_editor_text" => "set_editor_text",
                            _ => "extension_ui_request",
                        };
                        ctx.log.emit(json!({"kind":kind,
                            "id":ev.get("id").cloned().unwrap_or(Value::Null),
                            "method":method,
                            "title":ev.get("title").cloned().unwrap_or(Value::Null),
                            "message":ev.get("message").cloned().unwrap_or(Value::Null),
                            "statusKey":ev.get("statusKey").cloned().unwrap_or(Value::Null),
                            "statusText":ev.get("statusText").cloned().unwrap_or(Value::Null),
                            "text":ev.get("text").cloned().unwrap_or(Value::Null),
                            "response":Value::Null}));
                    } else {
                        ui_default(&ctx, &ev, peer);
                    }
                }
                // WP-1006: custom-pane lifecycle — the TUI renders it; the
                // sidecar only sends these when the `custom` capability is
                // on (headless runs never see them).
                "pane_open" | "pane_update" | "pane_close" => {
                    if let Some(id) = ev.get("id").and_then(Value::as_str) {
                        if ev.get("type").and_then(Value::as_str) == Some("pane_open") {
                            // WP-1207: remember the pane's origin peer (the
                            // TUI's pane_key is routed back to it).
                            ctx.rt.note_pane(id, peer);
                        } else if ev.get("type").and_then(Value::as_str) == Some("pane_close") {
                            ctx.rt.forget_pane(id);
                        }
                    }
                    if ctx.tui && ctx.ui_tx.send(ev.clone()).is_err() {
                        crate::corelog::line("[core] pane event dropped: TUI gone");
                    }
                }
                "extension_error" => {
                    crate::corelog::line(&format!("[core] extension_error: {ev}"));
                    ctx.log.emit(json!({"kind":"extension_error","extensionPath":ev.get("extensionPath").cloned().unwrap_or(Value::Null),
                        "event":ev.get("event").cloned().unwrap_or(Value::Null),"error":ev.get("error").cloned().unwrap_or(Value::Null)}));
                }
                "session_info_changed" => {
                    let name = ev.get("name").and_then(Value::as_str).map(str::to_string);
                    ctx.session.set_name(name.clone());
                    crate::corelog::line(&format!("[core] session name: {name:?}"));
                }
                "session_append_entry" => {
                    if let Some(entry) = ev.get("entry") {
                        ctx.session.append_entry(entry.clone());
                    }
                }
                "user_message" => {
                    let text = ev.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
                    crate::corelog::line(&format!("[core] extension user_message: {text}"));
                    // E5S5 bug round 2: mark the run active at acceptance
                    // (the extension was told the message was sent) — the
                    // session-swap guard sees it before the run starts.
                    // Steer for v0 = append to the same queue (drained in
                    // order); mid-turn the flag is already true (no-op).
                    ctx.run_active.store(true, std::sync::atomic::Ordering::SeqCst);
                    if ctx
                        .msg_tx
                        .send(Item::User(QueuedUser { text, source: "extension", steps: Vec::new(), images: Vec::new(), compact_summary: crate::model::DEFAULT_COMPACT_SUMMARY.to_string(), custom_trigger: None }))
                        .is_err()
                    {
                        // The agent loop is gone: the turn will never run
                        // — don't leave the swap gate stuck.
                        ctx.run_active.store(false, std::sync::atomic::Ordering::SeqCst);
                        crate::corelog::line("[core] extension user_message dropped — agent loop not running");
                    }
                }
                "providers_changed" => {
                    // WP-701: a registration arrived after ready; re-key routing.
                    ctx.rt.on_providers_changed(peer, &ev);
                }
                "tools_changed" => {
                    // WP-702: the extension tool set changed post-ready (MCP
                    // tools register on connection, lazy reconnect, unregister)
                    // — replace the ready.tools snapshot (per peer; the model
                    // set is merged across peers in `BridgeRuntime::model_tools`).
                    ctx.rt.on_tools_changed(peer, &ev);
                }
                "tools_activated" => {
                    // WP-1003 (protocol v5): the active set changed (setActiveTools
                    // or registration) — the model-visible ext set is filtered
                    // by it in merged_tool_defs.
                    ctx.rt.on_tools_activated(peer, &ev);
                }
                "set_model_request" => {
                    let id = ev.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                    let model_id = ev.get("modelId").and_then(Value::as_str).map(str::to_string);
                    let provider = ev.get("provider").and_then(Value::as_str).map(str::to_string);
                    // WP-406: validate first (catalog + driver build), only then
                    // swap; declines leave the active model untouched. IMPORTANT:
                    // no `return` here — a return would exit event_task, not just
                    // this arm, and kill the sidecar->core event pump.
                    let reply = |success: bool, data: Value| {
                        let mut line = json!({"id":id,"type":"response","command":"set_model_request","success":success});
                        if success { line["data"] = data; } else { line["error"] = data; }
                        ctx.rt.send_to(peer, line);
                    };
                    match (provider, model_id) {
                        // WP-1210: the shared cascade (the core-ext
                        // `set_model` vtable target runs the same one —
                        // `set_model_apply`).
                        (Some(p), Some(m)) => match crate::agent::set_model_apply(ctx.as_ref(), &p, &m) {
                            Ok(()) => reply(true, json!({"ok":true})),
                            Err(e) => reply(false, json!(e)),
                        },
                        _ => reply(false, json!("setModel requires provider and modelId")),
                    }
                }
                "set_thinking_level_request" => {
                    let id = ev.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                    // WP-1210: the shared apply (the core-ext
                    // `set_thinking_level` vtable target runs the same one).
                    let level = ev.get("level").and_then(Value::as_str);
                    let ok = crate::agent::set_thinking_level_apply(ctx.as_ref(), level);
                    ctx.rt.send_to(
                        peer,
                        json!({"id":id,"type":"response","command":"set_thinking_level_request","success":true,"data":{"ok":ok}}),
                    );
                }
                "set_theme_request" => {
                    // WP-607: pi.setTheme from an extension. The TUI applies the
                    // switch via the `set_theme` broadcast; headless runs reject
                    // (upstream theme switching is an interactive-mode feature).
                    let id = ev.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                    let name = ev.get("name").and_then(Value::as_str).map(str::to_string);
                    let reply = |success: bool, data: Value| {
                        let mut line =
                            json!({"id":id,"type":"response","command":"set_theme_request","success":success});
                        if success {
                            line["data"] = data;
                        } else {
                            line["error"] = data;
                        }
                        ctx.rt.send_to(peer, line);
                    };
                    match name {
                        Some(n) if ctx.tui => match crate::tui::theme::Theme::load(&ctx.agent_dir, &n) {
                            Ok(t) => {
                                ctx.log.emit_tui(json!({"kind":"set_theme","name":t.name}));
                                reply(true, json!({"ok":true}));
                            }
                            Err(e) => reply(false, json!(e)),
                        },
                        Some(n) => reply(
                            false,
                            json!(format!(
                                "theme {n:?} cannot be switched outside interactive (TUI) mode"
                            )),
                        ),
                        None => reply(false, json!("setTheme requires a theme name")),
                    }
                }
                "tool_call_request" => nested_tool(&ctx, &ev, peer).await,
                "mcp_server_register" => {
                    // E3S5 follow-up (D13): a user extension's
                    // pi.registerMcpServer forwarded by the sidecar — the
                    // core hosts the server itself (the same path as the
                    // configured servers: stdio + streamable HTTP, native
                    // tool execution). Rejection (invalid entry, duplicate,
                    // oauth/auth — D17) is a typed error response the
                    // sidecar surfaces to the extension; a successful
                    // registration re-fires mcp_servers_change with the
                    // core's FULL set (configured + extension-registered)
                    // so subscribing extensions observe the change.
                    let id = ev.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                    let name = ev.get("name").and_then(Value::as_str);
                    let config = ev.get("config").cloned().unwrap_or(Value::Null);
                    let owner = ev.get("extensionPath").and_then(Value::as_str);
                    let result = match name {
                        Some(n) => ctx.mcp.register_server(n, &config, owner),
                        None => Err("mcp_server_register needs a string name".into()),
                    };
                    match result {
                        Ok(()) => {
                            let n = name.unwrap_or_default().to_string();
                            crate::corelog::line(&format!("[core] mcp: extension-registered server \"{n}\" hosted by the core (D13 forward)"));
                            ctx.rt.send_unchecked_to(peer, json!({"id":id,"type":"response","command":"mcp_server_register","success":true}));
                            if !ctx.mcp.is_empty() {
                                ctx.rt.fan_out(json!({"type":"mcp_servers_change","event":{"type":"mcp_servers_change","servers":ctx.mcp.server_entries()}}));
                            }
                        }
                        Err(e) => {
                            crate::corelog::line(&format!("[core] mcp: extension registration rejected: {e}"));
                            ctx.rt.send_unchecked_to(peer, json!({"id":id,"type":"response","command":"mcp_server_register","success":false,"error":e}));
                        }
                    }
                }
                other => crate::corelog::line(&format!("[core] ignoring unknown sidecar event: {other}")),
                }
            }
            // WP-702 drain barrier: answer only after the events branch has
            // had priority (select polls branches in order).
            ping = tools_sync.recv() => {
                let Some(tx) = ping else { break };
                let _ = tx.send(());
            }
        }
    }
}

/// Headless default-answers path: blocking dialogs are answered with the
/// upstream defaults immediately (select/input/editor → cancelled, confirm →
/// false) and logged; F&F ui requests (notify, setStatus, ...) need no
/// reply. Every ui request is logged to the event log with its answer.
/// TUI mode (WP-604) does not use this path for dialogs: the TUI renders
/// them and answers with the user's choice.
fn ui_default(ctx: &Core, ev: &Value, peer: usize) {
    let (Some(id), Some(method)) = (
        ev.get("id").and_then(Value::as_str),
        ev.get("method").and_then(Value::as_str),
    ) else {
        return;
    };
    let title = ev.get("title").and_then(Value::as_str).unwrap_or_default();
    crate::corelog::line(&format!(
        "[core] extension ui '{method}' ({title}): upstream default applied (no human UI in v0)"
    ));
    let resp = if method == "confirm" {
        json!({"type":"extension_ui_response","id":id,"confirmed":false})
    } else if matches!(method, "select" | "input" | "editor") {
        json!({"type":"extension_ui_response","id":id,"cancelled":true})
    } else {
        Value::Null // F&F methods: no reply line
    };
    if !resp.is_null() {
        ctx.rt.send_to(peer, resp.clone());
    }
    ctx.log.emit(
        json!({"kind":"extension_ui_request","id":id,"method":method,
        "title":ev.get("title").cloned().unwrap_or(Value::Null),
        "message":ev.get("message").cloned().unwrap_or(Value::Null),
        "response":resp}),
    );
}

/// WP-406 + WP-1210: the `set_model_request` cascade — core-native
/// models.json (D11) → core-owned kimi (D15) → provider plugins (E4S1) →
/// extension-registered models (sidecar OR in-process core-ext —
/// `rt.ext_models` includes both) → the bundled catalog. On success the
/// active model, the session and the driver are swapped and the
/// `model_select` fan-out is sent. Shared by the sidecar's request line
/// and the core-ext `set_model` vtable target (WP-1210) — one cascade, two
/// entry points.
pub(crate) fn set_model_apply(ctx: &Core, provider: &str, model_id: &str) -> Result<(), String> {
    let switch = |model: Value| {
        let prev = ctx.model.lock().unwrap().0.clone();
        ctx.model.lock().unwrap().0 = model.clone();
        ctx.session.set_model(provider, model_id);
        if subscribed(ctx, "model_select") {
            ctx.rt.fan_out(json!({"type":"set_model","event":{"type":"model_select","model":model,"previousModel":prev,"source":"set"}}));
        }
    };
    if let Some(owner) = ctx.models_json.owner(provider, model_id) {
        match crate::models_json::build_driver(
            owner,
            model_id,
            &ctx.agent_dir,
            None,
            &ctx.wire_policy,
        ) {
            Ok(drv) => {
                switch(json!({"id":model_id,"provider":provider}));
                *ctx.provider.lock().unwrap() = Some(drv);
                apply_thinking_to_driver(ctx);
                Ok(())
            }
            Err(e) => Err(format!("cannot switch to {provider}/{model_id}: {e}")),
        }
    } else if provider == crate::oauth::KIMI_CODING {
        match crate::provider::build_provider(
            provider,
            Some(model_id),
            &ctx.agent_dir,
            &ctx.wire_policy,
        ) {
            Ok(Some(drv)) => {
                switch(json!({"id":model_id,"provider":provider}));
                *ctx.provider.lock().unwrap() = Some(drv);
                apply_thinking_to_driver(ctx);
                Ok(())
            }
            Ok(None) => Err(format!(
                "provider {provider} is not buildable at runtime (v0)"
            )),
            Err(e) => Err(format!("cannot switch to {provider}/{model_id}: {e}")),
        }
    } else if let Some(pl) = ctx.plugins.provider(provider).cloned() {
        match ctx.plugins.driver(&pl, Some(model_id), &ctx.agent_dir) {
            Ok(drv) => {
                switch(json!({"id":model_id,"provider":provider}));
                *ctx.provider.lock().unwrap() = Some(drv);
                apply_thinking_to_driver(ctx);
                Ok(())
            }
            Err(e) => Err(format!("cannot switch to {provider}/{model_id}: {e}")),
        }
    } else if ctx
        .rt
        .ext_models()
        .contains_key(&format!("{provider}/{model_id}"))
    {
        // Extension-registered model (a sidecar provider or an in-process
        // core-ext provider — WP-1210): routable through the bridge stream
        // / in-process pump; no bundled driver is built.
        switch(json!({"id":model_id,"provider":provider}));
        Ok(())
    } else if ctx.registry().resolve(provider, model_id).is_none() {
        Err(format!("unknown model {provider}/{model_id}"))
    } else {
        match crate::provider::build_provider(
            provider,
            Some(model_id),
            &ctx.agent_dir,
            &ctx.wire_policy,
        ) {
            Ok(Some(drv)) => {
                switch(json!({"id":model_id,"provider":provider}));
                *ctx.provider.lock().unwrap() = Some(drv);
                apply_thinking_to_driver(ctx);
                Ok(())
            }
            Ok(None) => Err(format!(
                "provider {provider} is not buildable at runtime (v0)"
            )),
            Err(e) => Err(format!("cannot switch to {provider}/{model_id}: {e}")),
        }
    }
}

/// E5S2: a swapped-in driver starts at level `off` — re-apply the session's
/// active thinking level so the next request already carries it.
fn apply_thinking_to_driver(ctx: &Core) {
    let level = ctx.model.lock().unwrap().1.clone();
    if let Some(l) = level.as_deref() {
        if let Some(d) = ctx.provider.lock().unwrap().as_ref() {
            d.set_thinking_level(Some(l));
        }
    }
    // E5S13: the session id rides the driver too (session-affinity headers
    // + prompt-cache key) — the driver is swapped per model, so it is
    // re-applied at every swap (and once at run start).
    if let Some(d) = ctx.provider.lock().unwrap().as_ref() {
        d.set_session_id(Some(&ctx.session.id()));
    }
}

/// WP-1210: the `set_thinking_level_request` apply (the shared half — the
/// core-ext `set_thinking_level` vtable target runs the same one): swap
/// the active thinking level, persist it on the session, fan out
/// `thinking_level_select`. Returns the reply's `ok` (a `null` level is a
/// no-op, as before).
pub(crate) fn set_thinking_level_apply(ctx: &Core, level: Option<&str>) -> bool {
    let prev = ctx
        .model
        .lock()
        .unwrap()
        .1
        .clone()
        .unwrap_or_else(|| "off".into());
    ctx.model.lock().unwrap().1 = level.map(str::to_string);
    if let Some(l) = level {
        ctx.session.set_thinking_level(l);
        // E5S2: the active driver must send this level on the next request.
        if let Some(d) = ctx.provider.lock().unwrap().as_ref() {
            d.set_thinking_level(Some(l));
        }
    }
    if subscribed(ctx, "thinking_level_select") {
        ctx.rt.fan_out(json!({"type":"set_thinking_level","event":{"type":"thinking_level_select","level":level,"previousLevel":prev}}));
    }
    level.is_some()
}

/// E5S21 (upstream bash.ts, pinned): the session env for the bash tool —
/// the current session id/file + the active model + the active thinking
/// level, plus the settings `shellPath`.
pub(crate) fn bash_env(ctx: &Core) -> tools::BashEnv {
    let model = ctx.model.lock().unwrap().0.clone();
    tools::BashEnv {
        shell_path: ctx.shell_path.clone(),
        session_id: Some(ctx.session.id()),
        session_file: Some(ctx.session.path().to_string_lossy().into_owned()),
        provider: model
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_string),
        model: model.get("id").and_then(Value::as_str).map(str::to_string),
        reasoning_level: ctx.model.lock().unwrap().1.clone(),
    }
}

/// Sidecar→core `tool_call_request` (nested `ctx.executeTool`): execute the
/// named tool with the normal hooks and answer with the `AgentToolResult`.
/// The nested result is NOT appended to the main transcript (upstream: nested
/// calls appear only in the parent result's nestedCalls). The reply goes back
/// to the requesting peer (WP-1207).
async fn nested_tool(ctx: &Core, ev: &Value, peer: usize) {
    let id = ev
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let call_id = ev
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("nested")
        .to_string();
    let name = ev
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let input = ev.get("input").cloned().unwrap_or_else(|| json!({}));
    let data = match execute_tool_call(ctx, &call_id, &name, &input, false).await {
        Ok((trm, _)) => {
            let mut d = json!({"content":trm.get("content").cloned().unwrap_or(json!([])),"isError":trm.get("isError").cloned().unwrap_or(json!(false))});
            if let Some(det) = trm.get("details") {
                d["details"] = det.clone();
            }
            if let Some(s) = trm.get("structuredContent") {
                d["structuredContent"] = s.clone();
            }
            d
        }
        Err(msg) => json!({"content":[{"type":"text","text":msg}],"details":{},"isError":true}),
    };
    ctx.rt.send_to(
        peer,
        json!({"id":id,"type":"response","command":"tool_call_request","success":true,"data":data}),
    );
}

enum ToolFailure {
    /// The (fake) model script named a tool that is neither built-in nor
    /// registered by any extension → model script error, abort non-zero.
    Unknown(String),
    /// Execution-level failure → recorded as an error tool result.
    Other(String),
}

/// `tool_call` decision (execute with the FINAL returned input) → execute
/// (built-in locally / extension over the bridge) → `tool_result` decision.
/// Returns (toolResult message, terminate hint). The `nested_tool` (sidecar
/// `tool_call_request`) and the core-ext `execute_tool` vtable target
/// (WP-1210) share it.
pub(crate) async fn execute_tool_call(
    ctx: &Core,
    call_id: &str,
    name: &str,
    input: &Value,
    barrier: bool,
) -> Result<(Value, bool), String> {
    let event = json!({"type":"tool_call","toolCallId":call_id,"toolName":name,"input":input});
    // Degraded default: no block, input unchanged (WP-1207: combined across
    // the peers — first `block` wins, the others' input mutations chain).
    let data = decision_data(
        ctx,
        ctx.rt.decision("tool_call", json!({"event":event})).await,
        "tool_call",
        &event,
        &json!({"result":Value::Null,"input":input}),
    );
    // The MCP extension's tool_call handler waits for the server's readiness
    // inside the decision; its `tools_changed` must be applied first. The
    // barrier is only meaningful for the agent-loop caller: event_task runs
    // events strictly in order, so its own queued `tools_changed` lines are
    // already applied when it reaches this point (and it cannot answer its
    // own ping — waiting here would self-deadlock the nested path).
    if barrier {
        sync_tool_set(ctx).await;
    }
    let blocked = data
        .pointer("/result/block")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let final_input = data
        .get("input")
        .cloned()
        .filter(|v| v.is_object())
        .unwrap_or_else(|| input.clone());
    let (content, details, is_error, terminate) = if blocked {
        let reason = data
            .pointer("/result/reason")
            .and_then(Value::as_str)
            .unwrap_or("no reason");
        (
            json!([{"type":"text","text":format!("Blocked by extension: {reason}")}]),
            json!({}),
            true,
            data.pointer("/result/terminate")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    } else {
        match run_tool(ctx, call_id, name, &final_input).await {
            Ok(r) => (r.content, r.details, r.is_error, r.terminate),
            Err(ToolFailure::Unknown(n)) => {
                return Err(format!(
                    "model script calls unknown tool '{n}' (neither built-in nor in ready.tools)"
                ))
            }
            Err(ToolFailure::Other(msg)) => {
                (json!([{"type":"text","text":msg}]), json!({}), true, false)
            }
        }
    };
    // WP-1009 (upstream 4be4cb4): name the model that can't see a read
    // image; the warning is TUI-only, the details field names the model.
    let mut details = details;
    let active = active_model(ctx);
    let image_warning = read_image_warning(
        name,
        &mut details,
        model_supports_image_value(&active, ctx.registry()),
        active
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("the active model"),
    );
    ctx.log.emit(json!({"kind":"tool_execution","name":name,"input":final_input,"blocked":blocked,"result_summary":summarize(&content),"warning":image_warning}));
    // E5S10: a read-tool image result reaches the TUI as an `image` event
    // (the TUI renders it inline on kitty/iterm2 terminals; the
    // tool_execution summary line stays the fallback for everything
    // else). The data rides the details field the read tool fills.
    // emit_tui (not emit): the multi-MB base64 must stay off the headless
    // NDJSON stdout — the core output contract (bug round 1 #6).
    if details.get("type").and_then(Value::as_str) == Some("image") {
        if let Some(data) = details.get("data").and_then(Value::as_str) {
            let mime = details
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("image")
                .to_string();
            let note = details
                .get("note")
                .and_then(Value::as_str)
                .unwrap_or("Read image file")
                .to_string();
            ctx.log
                .emit_tui(json!({"kind":"image","mime":mime,"data":data,"note":note}));
        }
    }
    Ok(finalize_tool_result(
        ctx,
        call_id,
        name,
        &final_input,
        content,
        details,
        is_error,
        terminate,
    )
    .await)
}

/// The message of an unwound panic payload (`&str` or `String` — the two
/// shapes `panic!` produces — else a placeholder): the host-visible detail
/// of a contained panic (bug round 1 #2). Takes `&dyn Any` (not
/// `&dyn Any + Send`): rustc 1.99's `downcast_ref` misses on the Send-
/// qualified trait object.
fn panic_message(payload: &dyn std::any::Any) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "a non-string panic payload".to_string()
    }
}

async fn run_tool(
    ctx: &Core,
    call_id: &str,
    name: &str,
    input: &Value,
) -> Result<tools::ExecResult, ToolFailure> {
    // WP11/E5S14: a tool the embedder registered in-process (upstream
    // `customTools`) — the registration is explicit intent, so it wins over
    // the built-ins (an SDK session has no bridge peers, so no collision
    // with an extension tool is possible there; every other surface leaves
    // the registry empty).
    let custom = ctx
        .custom_tools
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.name == name)
        .map(|t| t.execute.clone());
    if let Some(execute) = custom {
        // shortcut: v0 executors are synchronous — a blocking tool occupies
        // the agent task's worker thread; upgrade to the boxed-future
        // executor (the `ModelDriver` pattern) when a host needs to await
        // inside a tool.
        // Bug round 1 #2: a panicking host executor must not take the agent
        // task down (the house containment pattern — src/provider/plugin.rs
        // wraps every FFI vtable call the same way): the panic maps to an
        // error tool result, so the loop survives and the run settles.
        let outcome = match catch_unwind(AssertUnwindSafe(|| execute(input))) {
            Ok(outcome) => outcome,
            Err(payload) => {
                return Ok(tools::ExecResult {
                    content: json!([{"type":"text","text":format!(
                        "the tool '{name}' panicked: {}",
                        panic_message(&*payload)
                    )}]),
                    details: json!({}),
                    is_error: true,
                    terminate: false,
                });
            }
        };
        return Ok(tools::ExecResult {
            content: json!([{"type":"text","text":outcome.text}]),
            details: json!({}),
            is_error: outcome.is_error,
            terminate: false,
        });
    }
    // Upstream precedence: an extension tool shadows the built-in of the same
    // name. WP-1207: the tool's OWNING peer (a running one, architecture
    // order) decides — a degraded peer's tool is not routable.
    let ext_hit = ctx.rt.tool_owner(name).is_some();
    // E3S3: a tool of a CORE-OWNED configured MCP server executes natively —
    // no `extension_tool_call` hop (the sidecar does not hold the server).
    // The ext_hit check above wins on a name collision (upstream override
    // semantics: the sidecar-registered tool shadows the core's).
    if !ext_hit {
        if let Some((server, tool)) = ctx
            .mcp
            .owner_of(name)
            .or_else(|| ctx.mcp.server_prefix_of(name))
        {
            return Ok(core_mcp_call(ctx, &server, &tool, input).await);
        }
    }
    // E5S9: the three MCP resource tools execute natively against the core's
    // MCP host (upstream `extensions/mcp/resources.ts`); an extension tool of
    // the same name still wins (the `ext_hit` check above).
    if !ext_hit
        && matches!(
            name,
            "list_mcp_resources" | "list_mcp_resource_templates" | "read_mcp_resource"
        )
    {
        return Ok(core_resource_tool_call(ctx, name, input).await);
    }
    // E5S15: the core-native `tool_search` (upstream
    // `extensions/tool-search`) — ranks the host's searchable MCP tools
    // (codemode/deferred exposure) and declares the matches for the next
    // model call. An extension tool of the same name still wins (upstream:
    // the built-in is replaceable).
    if !ext_hit && name == crate::tool_search::TOOL_SEARCH_TOOL_NAME {
        return Ok(core_tool_search_call(ctx, input).await);
    }
    // E5S17: the core-native `codemode` (upstream `extensions/codemode`) —
    // runs a JavaScript script in an embedded QuickJS sandbox (rquickjs,
    // ADR 0007/D22). The script calls other tools through the SAME pipeline
    // (nested calls: validation, tool_call/tool_result hooks, permission
    // checks); an extension tool of the same name still wins (upstream: the
    // built-in is replaceable). A script failure is an error tool result that
    // keeps its partial output — never a model-script abort.
    if !ext_hit && name == crate::codemode::CODEMODE_TOOL_NAME {
        // Boxed: codemode's nested calls re-enter `execute_tool_call` →
        // `run_tool`, so the async future is a type-level cycle (a script
        // never calls codemode itself — it is filtered from the callable set —
        // but the compiler needs the indirection).
        return Ok(Box::pin(crate::codemode::execute::execute(ctx, call_id, input)).await);
    }
    // WP-702: MCP tool names (upstream `mcp__<server>__<tool>` scheme and the
    // resource tools) are bridge-routable even when the server never connected
    // (no entry in ext_tools): the sidecar answers "Unknown extension tool" and
    // the call records an error tool result instead of aborting the run as a
    // model-script error. Since E3S5 this is the graceful path for
    // `pi.registerMcpServer` servers (no host connects them — D13 final form)
    // and for hallucinated/unknown `mcp__` names.
    let mcp_name = name.starts_with("mcp__")
        || matches!(
            name,
            "list_mcp_resources" | "list_mcp_resource_templates" | "read_mcp_resource"
        );
    if !ext_hit && !mcp_name && tools::is_builtin(name) {
        return Ok(tools::execute_env(name, input, &bash_env(ctx)).await);
    }
    if !ext_hit && !mcp_name && !tools::is_builtin(name) {
        // Extension tools are dropped from the model's tool set while their
        // peer is degraded; a scripted call then records an error result
        // instead of crossing the bridge (and instead of aborting as a
        // model-script error — the tool WAS registered by some peer).
        if ctx.rt.known_tool(name) {
            return Err(ToolFailure::Other(format!(
                "extension tool '{name}' unavailable: bridge degraded"
            )));
        }
        return Err(ToolFailure::Unknown(name.to_string()));
    }
    match ctx
        .rt
        .request(
            "extension_tool_call",
            json!({"toolCallId":call_id,"toolName":name,"input":input}),
        )
        .await
    {
        Decision::Response(r) if r.get("success") == Some(&json!(true)) => {
            let d = r.get("data").cloned().unwrap_or(Value::Null);
            Ok(tools::ExecResult {
                content: d
                    .get("content")
                    .cloned()
                    .filter(|v| v.is_array())
                    .unwrap_or_else(|| json!([{"type":"text","text":"(no content)"}])),
                details: d.get("details").cloned().unwrap_or(json!({})),
                is_error: d.get("isError").and_then(Value::as_bool).unwrap_or(false),
                terminate: d.get("terminate").and_then(Value::as_bool).unwrap_or(false),
            })
        }
        Decision::Response(r) => Err(ToolFailure::Other(
            r.get("error")
                .and_then(Value::as_str)
                .unwrap_or("extension_tool_call failed")
                .to_string(),
        )),
        Decision::Unavailable => Err(ToolFailure::Other(
            "extension_tool_call unanswered: bridge degraded".into(),
        )),
    }
}

/// E3S3: one native MCP tool call (core-owned configured server). The
/// mapped `CallToolResult` flows through the normal tool_result pipeline
/// (content/details/isError; `terminate` is never set — as built-ins).
/// A failed call is an error tool result, never a model-script abort.
async fn core_mcp_call(ctx: &Core, server: &str, tool: &str, input: &Value) -> tools::ExecResult {
    match ctx.mcp.call(server, tool, input).await {
        Ok((content, is_error)) => tools::ExecResult {
            content,
            details: json!({ "server": server, "tool": tool }),
            is_error,
            terminate: false,
        },
        Err(e) => tools::ExecResult {
            content: json!([{ "type": "text", "text": e }]),
            details: json!({ "server": server, "tool": tool }),
            is_error: true,
            terminate: false,
        },
    }
}

/// E5S9: one native MCP resource-tool call (upstream
/// `extensions/mcp/resources.ts`): the listings reach the model as JSON text
/// (upstream `jsonResult`), the read as its content blocks. A typed failure
/// is an error tool result, never a model-script abort.
async fn core_resource_tool_call(ctx: &Core, name: &str, input: &Value) -> tools::ExecResult {
    let arg = |k: &str| {
        input
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let server = arg("server");
    let details = json!({ "tool": name, "server": server.clone().unwrap_or_default() });
    let result = match name {
        "list_mcp_resources" => {
            ctx.mcp
                .list_resources(server.as_deref(), arg("cursor").as_deref())
                .await
        }
        "list_mcp_resource_templates" => {
            ctx.mcp
                .list_resource_templates(server.as_deref(), arg("cursor").as_deref())
                .await
        }
        _ => match (server.as_deref(), arg("uri")) {
            (Some(server), Some(uri)) => ctx.mcp.read_resource(server, &uri).await,
            (None, _) => Err("server must be provided".to_string()),
            (Some(_), None) => Err("uri must be provided".to_string()),
        },
    };
    match result {
        Ok(value) => {
            // The read returns its content blocks; the listings are a JSON
            // text block (upstream `jsonResult`).
            let content = if name == "read_mcp_resource" {
                value
            } else {
                json!([{"type": "text", "text": value.to_string()}])
            };
            tools::ExecResult {
                content,
                details,
                is_error: false,
                terminate: false,
            }
        }
        Err(e) => tools::ExecResult {
            content: json!([{ "type": "text", "text": e }]),
            details,
            is_error: true,
            terminate: false,
        },
    }
}

/// E5S15: parse `tool_search`'s `limit` argument (upstream execute:
/// `limit ?? DEFAULT`, then `!Number.isInteger(max) || max <= 0` throws).
/// Upstream runs on JS doubles — `Number.isInteger(8.0)` is true and the
/// tool's own schema declares `"type": "number"` — so an integral float
/// (what a float-serializing gateway emits for `8`) is accepted like `8`,
/// and a huge integral value (`1e19`) saturates to `i64::MAX` instead of
/// erroring (Rust's float→int cast saturates; upstream keeps it). `Err`
/// is the typed error text.
fn tool_search_limit(input: &Value) -> Result<i64, &'static str> {
    const POSITIVE_INTEGER: &str = "limit must be a positive integer";
    match input.get("limit") {
        None => Ok(crate::tool_search::DEFAULT_TOOL_SEARCH_LIMIT),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(v) if v.fract() == 0.0 && v >= 1.0 => Ok(v as i64),
            _ => Err(POSITIVE_INTEGER),
        },
        Some(_) => Err(POSITIVE_INTEGER),
    }
}

/// E5S15: one `tool_search` call (upstream
/// `createToolSearchToolDefinition`'s execute): validate (typed errors —
/// never a model-script abort), wait for the searchable servers, rank the
/// host's documents (BM25, upstream), declare the matches (the host's
/// loaded set → `rebuild_tools` → the next turn's `merged_tool_defs`),
/// and answer with the upstream text shape + `details.loaded`.
async fn core_tool_search_call(ctx: &Core, input: &Value) -> tools::ExecResult {
    let typed_error = |text: &str| tools::ExecResult {
        content: json!([{ "type": "text", "text": text }]),
        details: json!({}),
        is_error: true,
        terminate: false,
    };
    let query = input.get("query").and_then(Value::as_str).unwrap_or("");
    if query.trim().is_empty() {
        return typed_error("query must not be empty");
    }
    // Upstream: `limit ?? DEFAULT`, then a positive integer.
    let max = match tool_search_limit(input) {
        Ok(v) => v,
        Err(text) => return typed_error(text),
    };
    // Upstream: tool_search waits for the servers it needs when it runs.
    ctx.mcp.await_indirect().await;
    let candidates = ctx.mcp.tool_search_documents();
    let documents: Vec<crate::tool_search::ToolSearchDocument> =
        candidates.iter().map(|c| c.document.clone()).collect();
    let matches = crate::tool_search::rank(query, &documents, max as usize);
    let names: Vec<String> = matches.iter().map(|m| m.name.clone()).collect();
    ctx.mcp.load_tools(&names);
    let loaded: Vec<(&str, &str)> = matches
        .iter()
        .filter_map(|m| {
            candidates
                .iter()
                .find(|c| c.document.name == m.name)
                .map(|c| (m.name.as_str(), c.description.as_str()))
        })
        .collect();
    tools::ExecResult {
        content: json!([{
            "type": "text",
            "text": crate::tool_search::result_text(&loaded)
        }]),
        details: json!({ "loaded": names }),
        is_error: false,
        terminate: false,
    }
}

/// `tool_result` decision; applies the returned mutation to the recorded
/// result. Upstream rule: replacing `content` without `structuredContent`
/// drops the structured content.
// 8 flat args mirror the wire message fields; grouping them would fight
// the event shape.
#[allow(clippy::too_many_arguments)]
async fn finalize_tool_result(
    ctx: &Core,
    call_id: &str,
    name: &str,
    input: &Value,
    content: Value,
    details: Value,
    is_error: bool,
    terminate: bool,
) -> (Value, bool) {
    let mut event = json!({"type":"tool_result","toolCallId":call_id,"toolName":name,"input":input,"content":content,"isError":is_error});
    if !details.is_null() {
        event["details"] = details.clone();
    }
    let data = decision_data(
        ctx,
        ctx.rt
            .decision("tool_result", json!({"event":event.clone()}))
            .await,
        "tool_result",
        &event,
        &Value::Null,
    );
    let mut result = json!({"role":"toolResult","toolCallId":call_id,"toolName":name,"content":content,"isError":is_error,"timestamp":now_ms()});
    if !details.is_null() {
        result["details"] = details.clone();
    }
    if !data.is_null() {
        if let Some(c) = data.get("content") {
            result["content"] = c.clone();
            if !data.get("structuredContent").is_some_and(|v| !v.is_null()) {
                result.as_object_mut().unwrap().remove("structuredContent");
            }
        }
        if let Some(d) = data.get("details") {
            result["details"] = d.clone();
        }
        if let Some(e) = data.get("isError").and_then(Value::as_bool) {
            result["isError"] = json!(e);
        }
        if let Some(s) = data.get("structuredContent") {
            if !s.is_null() {
                result["structuredContent"] = s.clone();
            }
        }
    }
    (result, terminate)
}

/// WP-603: the per-turn streaming callback — each text chunk becomes a
/// TUI-only `model_delta` event (never on the headless NDJSON stdout).
fn delta_emitter<'c>(
    ctx: &'c Core,
    turn_index: u32,
    rpc_skeleton: Arc<std::sync::Mutex<bool>>,
) -> Box<dyn FnMut(StreamDelta) + Send + 'c> {
    let thinking_open = Arc::new(std::sync::Mutex::new(false));
    Box::new(move |ev: StreamDelta| {
        if let StreamDelta::TextDelta { delta, .. } = &ev {
            ctx.log
                .emit_tui(json!({"kind":"model_delta","turnIndex":turn_index,"text":delta}));
            if ctx.out_mode == OutputMode::Json {
                json_delta(ctx, 0, delta);
            }
        }
        // E5S2: thinking streams to the TUI (its own block, never answer
        // text); headless Json keeps its text-only contract.
        if let StreamDelta::ThinkingDelta { delta } = &ev {
            ctx.log
                .emit_tui(json!({"kind":"thinking_delta","turnIndex":turn_index,"text":delta}));
        }
        // WP-802: Rpc mode carries the full upstream `message_update` event
        // set (text_start/delta/end, toolcall_start/delta/end);
        // E5S2 adds thinking_start/delta/end; Json keeps
        // its shipped text_delta-only contract.
        if ctx.out_mode == OutputMode::Rpc {
            // The message_start arrives with the first stream delta
            // (upstream `start` event parity), not before the model call.
            if !*rpc_skeleton.lock().unwrap() {
                let items: Vec<Value> = match &ev {
                    StreamDelta::TextStart { .. } => vec![json!({"type":"text","text":""})],
                    StreamDelta::ThinkingDelta { .. } => {
                        vec![json!({"type":"thinking","thinking":""})]
                    }
                    StreamDelta::ToolCallStart {
                        id,
                        name,
                        initial_args,
                        ..
                    } => {
                        let args = if initial_args.is_object() {
                            initial_args.clone()
                        } else {
                            json!({})
                        };
                        vec![json!({"type":"toolCall","id":id,"name":name,"arguments":args})]
                    }
                    _ => Vec::new(),
                };
                let active = ctx.model.lock().unwrap().0.clone();
                let m = rpc_assistant_message(
                    &Value::Array(items),
                    &active,
                    "stop",
                    &json!(crate::session::epoch_ms()),
                    0,
                    true,
                );
                jemit(ctx, json!({"type":"message_start","message":m}));
                *rpc_skeleton.lock().unwrap() = true;
            }
            // E5S2: the first thinking delta emits the thinking_start too.
            let mut thinking_started = *thinking_open.lock().unwrap();
            let ames: Vec<Value> = match &ev {
                StreamDelta::TextStart { index } => {
                    vec![json!({"type":"text_start","contentIndex":index})]
                }
                StreamDelta::TextDelta { index, delta } => {
                    vec![json!({"type":"text_delta","contentIndex":index,"delta":delta})]
                }
                StreamDelta::TextEnd { index, content } => {
                    vec![json!({"type":"text_end","contentIndex":index,"content":content})]
                }
                StreamDelta::ToolCallStart {
                    index, id, name, ..
                } => vec![
                    json!({"type":"toolcall_start","contentIndex":index,"id":id,"toolName":name}),
                ],
                StreamDelta::ToolCallDelta { index, delta } => {
                    vec![json!({"type":"toolcall_delta","contentIndex":index,"delta":delta})]
                }
                StreamDelta::ToolCallEnd { index, tool_call } => {
                    vec![json!({"type":"toolcall_end","contentIndex":index,"toolCall":tool_call})]
                }
                StreamDelta::ThinkingDelta { delta } => {
                    let mut v = Vec::new();
                    if !thinking_started {
                        v.push(json!({"type":"thinking_start","contentIndex":0}));
                    }
                    thinking_started = true;
                    v.push(json!({"type":"thinking_delta","contentIndex":0,"delta":delta}));
                    v
                }
                StreamDelta::ThinkingEnd { content, signature } => {
                    thinking_started = false;
                    if let Some(sig) = signature {
                        vec![
                            json!({"type":"thinking_end","contentIndex":0,"content":content,"thinkingSignature":sig}),
                        ]
                    } else {
                        vec![json!({"type":"thinking_end","contentIndex":0,"content":content})]
                    }
                }
            };
            *thinking_open.lock().unwrap() = thinking_started;
            for ame in ames {
                jemit(
                    ctx,
                    json!({"type":"message_update","usage":rpc_usage6(&crate::model::Usage::default()),"assistantMessageEvent":ame}),
                );
            }
        }
    })
}

/// WP-802: upstream `Usage` wire shape (the 6-key form with `totalTokens`
/// and the nested `cost` object; values are zeroed here — the cumulative
/// totals live in the session usage entries).
fn rpc_usage6(u: &crate::model::Usage) -> Value {
    let total = u.input + u.output;
    json!({"input":u.input,"output":u.output,"cacheRead":u.cache_read,"cacheWrite":u.cache_write,
        "totalTokens":total,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}})
}

/// WP-802: upstream assistant-message wire shape (key structure matches the
/// pinned upstream `AssistantMessage`; pi values where pi differs).
fn rpc_assistant_message(
    content: &Value,
    active: &Value,
    stop_reason: &str,
    ts: &Value,
    duration_ms: u64,
    skeleton: bool,
) -> Value {
    let usage = content
        .get("usage")
        .cloned()
        .unwrap_or(json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0}));
    let total = usage.get("input").and_then(Value::as_u64).unwrap_or(0)
        + usage.get("output").and_then(Value::as_u64).unwrap_or(0);
    // The upstream wire tool-call items use {type,id,name,arguments}; the
    // stored compact form uses {id,input,name,type}.
    let content = match content {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|it| {
                    if it.get("type").and_then(Value::as_str) == Some("toolCall")
                        && it.get("input").is_some()
                    {
                        json!({"type":"toolCall","id":it.get("id").cloned().unwrap_or(Value::Null),
                    "name":it.get("name").cloned().unwrap_or(Value::Null),
                    "arguments":it.get("input").cloned().unwrap_or(Value::Null)})
                    } else {
                        it.clone()
                    }
                })
                .collect(),
        ),
        other => other.clone(),
    };
    let mut m = json!({"role":"assistant","content":content,"api":active.get("id").cloned().unwrap_or(Value::Null),
        "provider":active.get("provider").cloned().unwrap_or(Value::Null),"model":active.get("id").cloned().unwrap_or(Value::Null),
        "usage":{"input":usage.get("input").cloned().unwrap_or(json!(0)),"output":usage.get("output").cloned().unwrap_or(json!(0)),
            "cacheRead":usage.get("cacheRead").cloned().unwrap_or(json!(0)),"cacheWrite":usage.get("cacheWrite").cloned().unwrap_or(json!(0)),
            "totalTokens":total,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
        "stopReason":stop_reason,"timestamp":ts.clone()});
    if !skeleton {
        // The upstream wire always carries the raw provider stop reason
        // (tool_calls -> toolUse is the only mapping pi v0 produces).
        m["rawStopReason"] = json!(if stop_reason == "toolUse" {
            "tool_calls"
        } else {
            stop_reason
        });
        m["thinkingLevel"] = json!("off");
        m["durationMs"] = json!(duration_ms);
    }
    m
}

/// E5S1: the run's prompt parts, built fresh per call — the rendered base
/// prompt (upstream shape, `src/prompt.rs`) + its section map (the RPC
/// wire's `SystemMessage.sections`). Reflects the CURRENT active tool set,
/// trust state and on-disk context files (the per-run rebuild is the same
/// seam as the spon snapshot below).
fn run_prompt_parts(ctx: &Core) -> (String, Vec<(String, String)>) {
    let cwd_str = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cwd = std::path::Path::new(&cwd_str);
    // E5S12 slice B: the CLI prompt flags override the SYSTEM.md /
    // APPEND_SYSTEM.md discovery (upstream resource-loader.ts: the CLI
    // source wins over the discovered file; an empty value is absent).
    let cli_preamble = ctx
        .system_prompt_override
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(crate::prompt::resolve_prompt_input);
    let system_md = if cli_preamble.is_some() {
        None
    } else {
        crate::prompt::discover_system_prompt(cwd, &ctx.agent_dir, ctx.project_trusted)
    };
    let custom_preamble: Option<String> = cli_preamble.or_else(|| system_md.map(|(_, c)| c));
    let cli_append = if ctx.append_system_prompt.is_empty() {
        None
    } else {
        Some(
            ctx.append_system_prompt
                .iter()
                .filter(|s| !s.is_empty())
                .map(|s| crate::prompt::resolve_prompt_input(s))
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    };
    let append_md = if cli_append.is_some() {
        None
    } else {
        crate::prompt::discover_append_system_prompt(cwd, &ctx.agent_dir, ctx.project_trusted)
    };
    let append: Option<String> = cli_append.or(append_md);
    // E5S12 slice B (`-nc`): no context-file discovery at all.
    let context_files = if ctx.no_context_files {
        Vec::new()
    } else {
        crate::prompt::discover_context_files(cwd, &ctx.agent_dir)
    };
    let skills_block = crate::skills::format_for_prompt(&ctx.skills);
    let input = crate::prompt::PromptInput {
        custom_preamble: custom_preamble.as_deref(),
        append: append.as_deref(),
        selected_tools: merged_tool_names(ctx),
        skills: skills_block,
        context_files,
        // E5S9: the core MCP host renders the `mcp_servers` section (the
        // upstream mcp extension's contribution to the section map).
        mcp_servers: ctx.mcp.servers_section(),
        cwd: &cwd_str,
    };
    (
        crate::prompt::render(&input),
        crate::prompt::section_map(&input),
    )
}

/// WP-802: the upstream system-message wire shape emitted around every run
/// (key structure only — the prompt section values are pi's own).
fn rpc_system_message(ctx: &Core) -> Value {
    let (_, sections) = run_prompt_parts(ctx);
    let sections: serde_json::Map<String, Value> = sections
        .into_iter()
        .map(|(name, content)| (name, Value::String(content)))
        .collect();
    let tools_added: Vec<Value> = merged_tool_defs(ctx)
        .iter()
        .map(|t| {
            json!({"name":t.get("name").cloned().unwrap_or(Value::Null),
            "description":t.get("description").cloned().unwrap_or(Value::Null),
            "parameters":t.get("parameters").cloned().unwrap_or(json!({})),
            "constrainedSampling":{"type":"json_schema","strict":"prefer"}})
        })
        .collect();
    json!({"role":"system","content":"","sections":sections,"timestamp":now_ms(),"toolsAdded":tools_added})
}

pub async fn agent_task(ctx: Arc<Core>, mut items: mpsc::UnboundedReceiver<Item>) {
    // E5S13: the initial driver gets the session id (the swap path applies
    // it again per model change).
    apply_thinking_to_driver(&ctx);
    let mut index = 0u32;
    loop {
        let Some(item) = items.recv().await else {
            break;
        };
        match item {
            Item::End => break,
            // E5S5 slice 1: `/compact [instructions]` (audit 2.B) — runs
            // the existing compaction path on demand, reports the outcome
            // in the transcript. WP10/E5S3: the RPC handler gets the
            // outcome back over the reply channel (the upstream error
            // strings for the two "cannot run" cases).
            Item::Compact(instructions, reply) => {
                if let Some(reply) = reply {
                    // WP10/E5S3 — the RPC front door: the outcome JSON (or
                    // the upstream typed-error strings) goes back over the
                    // channel; the TUI outcome lines have no consumer in
                    // RPC mode.
                    let outcome = compact_run(&ctx, instructions.as_deref()).await;
                    let mapped = outcome.map(|o| o.result).map_err(|f| match f {
                        CompactFail::TooSmall => {
                            "Nothing to compact (session too small)".to_string()
                        }
                        CompactFail::AlreadyCompacted => "Already compacted".to_string(),
                        CompactFail::Other(m) => m,
                    });
                    let _ = reply.send(mapped);
                } else {
                    // E5S5 slice 1 — the TUI fire-and-forget path.
                    compact_on_demand(&ctx, instructions.as_deref()).await;
                }
            }
            // WP10/E5S3: the RPC `clear_queue` — drain everything already
            // queued (the reply carries the dropped texts). A nested
            // ClearQueue answers empty; a drained `End` sentinel exits the
            // loop (the shutdown path must not hang on a re-blocked recv).
            Item::ClearQueue(reply) => {
                let mut texts = Vec::new();
                let mut saw_end = false;
                while let Ok(item) = items.try_recv() {
                    match item {
                        Item::User(u) => texts.push(u.text),
                        Item::Compact(_, r) => {
                            if let Some(r) = r {
                                let _ = r.send(Err(
                                    "compaction dropped — the queue was cleared".to_string()
                                ));
                            }
                        }
                        Item::ClearQueue(r) => {
                            let _ = r.send(Vec::new());
                        }
                        Item::End => {
                            saw_end = true;
                            break;
                        }
                    }
                }
                let _ = reply.send(texts);
                if saw_end {
                    break;
                }
            }
            Item::User(u) => {
                index += 1;
                ctx.log.emit(
                    json!({"kind":"user_input","index":index,"source":u.source,"text":u.text}),
                );
                // E5S10: the `--image` attachments reach the TUI as
                // `image` events (kitty/iterm2 terminals render them
                // inline; every other terminal keeps the note-line
                // fallback). RPC/print mode ignores the kind. emit_tui
                // (not emit): the base64 payload must stay off the
                // headless NDJSON stdout (bug round 1 #6).
                for (mime, data) in &u.images {
                    ctx.log.emit_tui(json!({
                        "kind":"image",
                        "mime":mime,
                        "data":data,
                        "note":format!("Attached image [{mime}]"),
                    }));
                }
                // E5S5 bug round 2: the flag is already set at prompt
                // acceptance (RPC/TUI/extension); this re-store is a no-op
                // for the direct case and load-bearing for a queued
                // follow-up (the flag was cleared when the previous run
                // settled, just before this item was dequeued).
                ctx.run_active
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let err = run_agent(&ctx, &u).await.err();
                // THE single clear point: every way a run ends (Ok, Err,
                // the input-"handled" early return inside run_agent)
                // passes through here — a stuck-true flag would lock the
                // user out of /new /fork /clone forever.
                ctx.run_active
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                if let Some(msg) = err {
                    crate::corelog::line(&format!("[core] agent run failed: {msg}"));
                    // WP-610: Json mode surfaces the failure in-stream (the
                    // upstream error assistant message); Text mode stays
                    // silent on stdout (the error goes to stderr + exit 1).
                    if ctx.out_mode == OutputMode::Json || ctx.out_mode == OutputMode::Rpc {
                        jemit(
                            &ctx,
                            json!({"type":"message_end","message":{"role":"assistant","content":[],
                            "stopReason":"error","errorMessage":msg,"timestamp":crate::session::now_iso()}}),
                        );
                        jemit(
                            &ctx,
                            json!({"type":"agent_end","messages":[],"willRetry":false}),
                        );
                        jemit(&ctx, json!({"type":"agent_settled","aborted":false}));
                    }
                    *ctx.fail.lock().unwrap() = Some(msg);
                    break; // remaining queued items are dropped (v0)
                }
            }
        }
    }
    if let Some(d) = ctx.done.lock().unwrap().take() {
        let _ = d.send(());
    }
}

/// One agent run: `input` decision → user message → `before_agent_start` →
/// `agent_start` → turns (`context_with_system` → model output events → tool
/// calls → `turn_end`) → `agent_end`.
async fn run_agent(ctx: &Core, u: &QueuedUser) -> Result<(), String> {
    // The fake driver is stateful (script queue) and built once per run; live
    // provider drivers are re-read per turn so a runtime setModel (WP-406)
    // applies to the next turn.
    let fake_driver: Option<Box<dyn ModelDriver>> = match ctx.provider.lock().unwrap().as_ref() {
        Some(_) => None,
        None => {
            if u.steps.is_empty() {
                // No scripted model: deterministic echo turn (prompt runs and
                // TUI messages alike; the fake driver is a test double).
                Some(Box::new(FakeDriver::echo_mode(&u.compact_summary)))
            } else {
                Some(Box::new(
                    FakeDriver::from_steps(&u.steps, &u.compact_summary)
                        .map_err(|e| e.to_string())?,
                ))
            }
        }
    };

    // `input` decision: transforms chain; "handled" drops the input (no turn).
    // WP-1216: a custom-triggered run (the core-ext `sendMessage`
    // `triggerTurn`) has no user input — no `input` decision, no user
    // message: the trigger (already persisted to the session) stands in
    // for both, and the run's `before_agent_start` carries
    // `messageType: "custom"` + the message.
    let mut custom_trigger = u.custom_trigger.clone();
    let mut text = u.text.clone();
    if custom_trigger.is_none() && subscribed(ctx, "input") {
        let event = json!({"type":"input","text":u.text,"source":u.source});
        let data = decision_data(
            ctx,
            ctx.rt
                .decision("input", json!({"event":event.clone()}))
                .await,
            "input",
            &event,
            &json!({"action":"continue"}),
        );
        match data.get("action").and_then(Value::as_str) {
            Some("handled") => {
                crate::corelog::line("[core] input handled by extension; no agent turn");
                return Ok(());
            }
            Some("transform") => {
                if let Some(t) = data.get("text").and_then(Value::as_str) {
                    text = t.to_string();
                }
            }
            _ => {} // null / continue → original input
        }
    }

    let is_rpc = ctx.out_mode == OutputMode::Rpc;
    let user_msg: Value = if let Some(trigger) = &custom_trigger {
        // The custom trigger message (role "custom" + content) — the
        // RPC wire slots use it where a user message would be.
        trigger.clone()
    } else {
        let mut user_content: Vec<Value> = vec![json!({"type":"text","text":text})];
        for (mime, data) in &u.images {
            user_content.push(json!({"type":"image","mimeType":mime,"data":data}));
        }
        let user_msg =
            json!({"role":"user","content":user_content,"timestamp":crate::session::now_iso()});
        ctx.session.append_message(&user_msg);
        // WP-802: in Rpc mode the user message events follow agent_start +
        // turn_start (upstream order); other modes keep the early start.
        if !is_rpc {
            jemit(
                ctx,
                json!({"type":"message_start","message":user_msg.clone()}),
            );
        }
        user_msg
    };

    // `before_agent_start`: prepend returned custom messages; a returned
    // systemPrompt (present only when a handler changed it) replaces the prompt
    // for this run.
    let mut custom: Vec<Value> = Vec::new();
    // E3S3: the first prompt waits for the core's servers whose configured
    // exposure includes `direct` (upstream `waitForDirectServers`, 10 s cap,
    // once per session) so their tools are declared in the first turn — the
    // sidecar used to do this in its mcp extension's before_agent_start.
    ctx.mcp.await_direct().await;
    // E5S1: the upstream-shaped base prompt — preamble + `<tools>`/`<rules>`
    // (the active tools' contributions), a discovered SYSTEM.md (replaces
    // the prompt) + APPEND_SYSTEM.md (the `addendum` section), the
    // discovered context files (global + ancestor walk), the skills block,
    // the cwd. Built FRESH per run, like the spon snapshot below (the active
    // tool set can change mid-session). A handler-returned systemPrompt
    // still replaces the whole prompt; a sections patch still appends.
    let (mut system_prompt, _) = run_prompt_parts(ctx);
    // WP-1003 follow-up: drain sidecar lines queued before the previous
    // run's last response (e.g. the tools_activated an extension tool's
    // execute flushed with its response) — the declaration below is built
    // from the active set and must see them. This runs in the agent-loop
    // context, so the barrier cannot self-deadlock event_task.
    sync_tool_set(ctx).await;
    if subscribed(ctx, "before_agent_start") {
        let event = if custom_trigger.is_some() {
            // The custom-triggered run (WP-1216): the upstream
            // `messageType: "custom"` event — handlers gate on it (the
            // plan-mode injection skips it: the context of the last
            // prompt is already in the conversation).
            json!({"type":"before_agent_start","messageType":"custom","message":custom_trigger.take().unwrap()})
        } else {
            json!({"type":"before_agent_start","messageType":"user","prompt":text})
        };
        // BuildSystemPromptOptions subset for the sidecar: core cwd, currently
        // active built-in tool names, the discovered skills, empty sections
        // (handlers mutate in place). Built FRESH each run, so the snapshot
        // reflects the CURRENT active tools (the original's per-turn
        // `event.systemPromptOptions` read, WP-1214) — including any
        // core-ext `set_active_tools` override (WP-1216: the active set
        // CAN change mid-session; the fresh snapshot picks it up with no
        // port change).
        let skills: Vec<Value> = ctx
            .skills
            .iter()
            .map(|s| {
                json!({"name": s.name, "description": s.description,
                       "filePath": s.file_path.to_string_lossy(),
                       "baseDir": s.base_dir.to_string_lossy()})
            })
            .collect();
        let spon = json!({
            "cwd": std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            "selectedTools": merged_tool_names(ctx),
            "skills": skills,
            "sections": {},
        });
        let req =
            json!({"event":event,"systemPrompt":system_prompt.clone(),"systemPromptOptions":spon});
        let data = decision_data(
            ctx,
            ctx.rt.decision("before_agent_start", req.clone()).await,
            "before_agent_start",
            &req,
            &Value::Null,
        );
        if let Some(ms) = data.get("messages").and_then(Value::as_array) {
            // Upstream agent-session.ts: handler results are role-less
            // Pick<CustomMessage>; re-tag them at ingestion.
            custom = ms.iter().map(normalize_custom_message).collect();
        }
        // WP-1214: a returned systemPrompt (a forced prompt) is opaque and
        // wins; otherwise the section set/delete patch renders into the
        // run's prompt (upstream: the structural mutation renders through
        // the prompt builder, a forced prompt suppresses it).
        if let Some(p) = data.get("systemPrompt").and_then(Value::as_str) {
            system_prompt = p.to_string();
        } else if let Some(sections) = data.get("sections").and_then(Value::as_object) {
            system_prompt = apply_prompt_sections(&system_prompt, sections);
        }
        // The MCP extension's before_agent_start handler waits for servers with
        // `direct` tools; its `tools_changed` must be applied before the turn's
        // tool declarations are built.
        sync_tool_set(ctx).await;
    }

    if subscribed(ctx, "agent_start") {
        ctx.rt
            .fan_out(json!({"type":"agent_start","event":{"type":"agent_start"}}));
    }
    ctx.log.emit(json!({"kind":"agent_start"}));
    jemit(ctx, json!({"type":"agent_start"}));
    let run_start = ctx.session.transcript().len();
    // WP-704: the run's compaction settings (None = auto-compaction off).
    let compaction = compaction_settings(ctx);

    let mut turn_index = 0u32;
    loop {
        // Same drain as at run start, per turn: an extension tool executed in
        // an earlier turn may have activated deferred tools, and this turn's
        // build_conversation reads the active set.
        sync_tool_set(ctx).await;
        // WP-704: auto compaction at the context threshold — checked before
        // build_conversation so the summarized conversation is what this
        // turn's model call sees; after a successful compaction the loop
        // continues with the projected transcript.
        if let Some((window, reserve, keep)) = compaction {
            let system_msg = json!({"role":"system","content":system_prompt,"toolsAdded":merged_tool_defs(ctx),"timestamp":now_ms()});
            let check_convo = build_conversation(ctx, &system_prompt, &custom);
            let context_tokens = crate::session::estimate_context_tokens(&check_convo);
            if crate::session::should_compact(context_tokens, window, reserve) {
                let entries = ctx.session.entries();
                if let Some(pre) = crate::session::prepare_compaction(&entries, &system_msg, keep) {
                    // The auto path keeps going regardless of the outcome
                    // (the failure events fire inside run_compaction).
                    let _ =
                        run_compaction(ctx, fake_driver.as_deref(), &system_msg, &pre, "threshold")
                            .await;
                } else {
                    crate::corelog::line("[core] compaction threshold reached, nothing to summarize (session too small)");
                }
            }
        }
        // `context` always answers data:null; the single emitContext runs on
        // `context_with_system` — send the full transcript and use the returned
        // conversation as-is for the provider request (sidecar may transform it).
        let mut convo = build_conversation(ctx, &system_prompt, &custom);
        if subscribed(ctx, "context_with_system") {
            let event = json!({"type":"context_with_system","messages":convo.clone()});
            let resp = decision_data(
                ctx,
                ctx.rt
                    .decision("context_with_system", json!({"event":event.clone()}))
                    .await,
                "context_with_system",
                &event,
                &Value::Null,
            );
            if let Some(ms) = resp.as_array() {
                convo = ms.clone();
                // A handler-returned conversation re-serialized the wire
                // shape — normalize it back to the stored form (the
                // provider + `convert_to_llm` see `input`).
                normalize_stored_tool_calls(&mut convo);
            }
        }

        // WP-610: turn_start now precedes the model call (the upstream
        // order; the events carry the same payload).
        if subscribed(ctx, "turn_start") {
            ctx.rt.fan_out(json!({"type":"turn_start","event":{"type":"turn_start","turnIndex":turn_index,"timestamp":now_ms()}}));
        }
        ctx.log
            .emit(json!({"kind":"turn_start","turnIndex":turn_index}));
        jemit(ctx, json!({"type":"turn_start"}));
        // WP-802: upstream order for the first turn — the run's initial
        // messages (system, user) stream after agent_start + turn_start.
        if is_rpc && turn_index == 0 {
            let sys = rpc_system_message(ctx);
            jemit(ctx, json!({"type":"message_start","message":sys.clone()}));
            jemit(ctx, json!({"type":"message_end","message":sys}));
            // The wire user message uses the upstream epoch-ms timestamp.
            let user_wire = json!({"role":"user","content":user_msg.get("content").cloned().unwrap_or(Value::Null),
                "timestamp":crate::session::epoch_ms()});
            jemit(
                ctx,
                json!({"type":"message_start","message":user_wire.clone()}),
            );
            jemit(ctx, json!({"type":"message_end","message":user_wire}));
        }
        // WP-610: the assistant message_start (skeleton) opens the stream
        // before the driver call — the deltas land between start and end.
        if ctx.out_mode == OutputMode::Json {
            let active = ctx.model.lock().unwrap().0.clone();
            jemit(
                ctx,
                json!({"type":"message_start","message":{"role":"assistant",
                "content":[],"usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "api":active.get("id").cloned().unwrap_or(Value::Null),
                "provider":active.get("provider").cloned().unwrap_or(Value::Null),
                "model":active.get("id").cloned().unwrap_or(Value::Null)}}),
            );
        }
        // WP-802: the RPC message_start lands with the first stream delta;
        // turns without deltas get it right before the message_end.
        let rpc_skeleton = Arc::new(std::sync::Mutex::new(false));
        let model_start = Instant::now();

        // WP-603: streamed text chunks become TUI-only `model_delta` events
        // (the headless NDJSON contract keeps its single `model_output`).
        let turn = model_call(
            ctx,
            fake_driver.as_deref(),
            &convo,
            delta_emitter(ctx, turn_index, rpc_skeleton.clone()),
        )
        .await?;

        // Usage accounting (WP-407): per-turn session entry + cumulative
        // total; cost from the bundled registry (unknown model → 0).
        if turn.usage != crate::model::Usage::default() {
            let active = ctx.model.lock().unwrap().0.clone();
            let p = active
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("fake")
                .to_string();
            let m = active
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("fake")
                .to_string();
            let cost = turn
                .usage
                .cost_usd(ctx.registry().resolve(&p, &m).map(|x| &x.cost));
            ctx.session.set_usage(&turn.usage, cost);
            ctx.usage_total.lock().unwrap().add(&turn.usage);
            *ctx.cost_total.lock().unwrap() += cost;
        }
        // E5S20: the status bar's usage + context-usage update (TUI-only,
        // per turn; fake runs emit zeros — upstream footer.ts shape).
        {
            let u = *ctx.usage_total.lock().unwrap();
            let (tokens, window) = context_usage(ctx);
            let cache_hit = (turn.usage.cache_read > 0 || turn.usage.cache_write > 0).then(|| {
                let p = turn.usage.input + turn.usage.cache_read + turn.usage.cache_write;
                if p > 0 {
                    (turn.usage.cache_read as f64 / p as f64) * 100.0
                } else {
                    0.0
                }
            });
            ctx.log.emit_tui(json!({
                "kind": "usage",
                "input": u.input,
                "output": u.output,
                "cacheRead": u.cache_read,
                "cacheWrite": u.cache_write,
                "cost": *ctx.cost_total.lock().unwrap(),
                "cacheHit": cache_hit,
                "ctxTokens": tokens,
                "ctxWindow": window,
            }));
        }
        // The fake model does not stream: message_start + message_end only.
        let assistant = assistant_message(&turn, &ctx.model.lock().unwrap().0);
        if subscribed(ctx, "message_start") {
            ctx.rt.fan_out(json!({"type":"message_start","event":{"type":"message_start","message":assistant}}));
        }
        if subscribed(ctx, "message_end") {
            ctx.rt.fan_out(
                json!({"type":"message_end","event":{"type":"message_end","message":assistant}}),
            );
        }
        // WP-610: message_end carries the final assistant message (the
        // skeleton message_start + the on_delta updates came first).
        let msg_id = ctx.session.append_message(&assistant);
        // WP-802: Rpc carries the upstream wire shape (full usage/cost,
        // thinkingLevel, durationMs); other modes keep the stored shape.
        let assistant_wire = if is_rpc {
            let stop = assistant
                .get("stopReason")
                .and_then(Value::as_str)
                .unwrap_or("stop");
            let wire = rpc_assistant_message(
                &assistant.get("content").cloned().unwrap_or(json!([])),
                &ctx.model.lock().unwrap().0,
                stop,
                &json!(crate::session::epoch_ms()),
                model_start.elapsed().as_millis() as u64,
                false,
            );
            // A turn without stream deltas never emitted the message_start:
            // it lands here (upstream emits a start at stream start).
            if !*rpc_skeleton.lock().unwrap() {
                jemit(ctx, json!({"type":"message_start","message":wire.clone()}));
            }
            wire
        } else {
            assistant.clone()
        };
        jemit(
            ctx,
            json!({"type":"message_end","message":assistant_wire.clone()}),
        );
        ctx.log.emit(
            json!({"kind":"model_output","turnIndex":turn_index,"text":turn.text.as_deref(),
            "toolCalls":turn.tool_calls.iter().map(|t| t.name.as_str()).collect::<Vec<_>>()}),
        );
        if ctx.out_mode == OutputMode::Text {
            if let Some(t) = &turn.text {
                *ctx.text_final.lock().unwrap() = Some(t.clone());
            }
        }

        let mut tool_results: Vec<Value> = Vec::new();
        // WP-802: Rpc wire tool-result shapes for turn_end/agent_end.
        let mut tool_result_wires: Vec<Value> = Vec::new();
        let mut tool_result_ids: Vec<String> = Vec::new();
        let mut all_terminate = true;
        for tc in &turn.tool_calls {
            // WP-610: upstream tool_execution_start before the run (args).
            jemit(
                ctx,
                json!({"type":"tool_execution_start","toolCallId":tc.id,"toolName":tc.name,"args":tc.input}),
            );
            if is_rpc {
                // WP-802: the execution stream opens with an empty partial
                // result (upstream update parity for the v0 non-streaming
                // tool surface).
                jemit(
                    ctx,
                    json!({"type":"tool_execution_update","toolCallId":tc.id,"toolName":tc.name,
                    "args":tc.input,"partialResult":{"content":[]}}),
                );
            }
            let tool_start = Instant::now();
            match execute_tool_call(ctx, &tc.id, &tc.name, &tc.input, true).await {
                Ok((trm, terminate)) => {
                    tool_result_ids.push(ctx.session.append_message(&trm));
                    // WP-610: upstream tool_execution_end (result + isError);
                    // WP-802: Rpc carries the full result shape and the
                    // measured durationMs.
                    let is_error = trm
                        .get("content")
                        .and_then(Value::as_array)
                        .map(|c| c.iter().any(|x| x.get("isError") == Some(&json!(true))))
                        .unwrap_or(false);
                    let dur = tool_start.elapsed().as_millis() as u64;
                    let content = trm.get("content").cloned().unwrap_or(json!([]));
                    let te = if is_rpc {
                        jemit(
                            ctx,
                            json!({"type":"tool_execution_update","toolCallId":tc.id,"toolName":tc.name,
                            "args":tc.input,"partialResult":{"content":content.clone(),"details":{}}}),
                        );
                        json!({"type":"tool_execution_end","toolCallId":tc.id,"toolName":tc.name,
                            "result":{"content":content,
                                "structuredContent":trm.get("details").cloned().unwrap_or(json!({}))},
                            "isError":is_error,"durationMs":dur})
                    } else {
                        json!({"type":"tool_execution_end","toolCallId":tc.id,"toolName":tc.name,
                            "result":content,"isError":is_error})
                    };
                    jemit(ctx, te);
                    // WP-802: the toolResult message is a message event too
                    // (upstream emits message_start/end for it as well);
                    // the wire shape drops the stored `details` and carries
                    // the measured duration.
                    let trm_wire = if is_rpc {
                        json!({"role":"toolResult","toolCallId":tc.id,"toolName":tc.name,
                            "content":trm.get("content").cloned().unwrap_or(json!([])),
                            "isError":is_error,"durationMs":dur,
                            "timestamp":trm.get("timestamp").cloned().unwrap_or(json!(crate::session::epoch_ms()))})
                    } else {
                        trm.clone()
                    };
                    if is_rpc {
                        tool_result_wires.push(trm_wire.clone());
                    }
                    jemit(
                        ctx,
                        json!({"type":"message_start","message":trm_wire.clone()}),
                    );
                    jemit(ctx, json!({"type":"message_end","message":trm_wire}));
                    tool_results.push(trm);
                    if !terminate {
                        all_terminate = false;
                    }
                }
                Err(msg) => return Err(msg), // unknown tool = model script error
            }
        }

        if subscribed(ctx, "turn_end") {
            ctx.rt.fan_out(json!({"type":"turn_end","event":{"type":"turn_end","turnIndex":turn_index,"message":assistant,"toolResults":tool_results,
                "messageEntryId":msg_id,"toolResultEntryIds":tool_result_ids,"entries":[],"continue":true,"outcome":"completed",
                "context":{"contextEntries":[],"contextMessages":[],"llmMessages":[],"pendingMessages":[],"canContinue":false}}}));
        }
        ctx.log
            .emit(json!({"kind":"turn_end","turnIndex":turn_index}));
        // WP-802: the json/rpc stream carries turn_end (upstream
        // AgentSessionEvent parity; Rpc uses the full wire shape).
        let turn_msg = if is_rpc {
            assistant_wire.clone()
        } else {
            assistant.clone()
        };
        let turn_results = if is_rpc {
            tool_result_wires.clone()
        } else {
            tool_results.clone()
        };
        jemit(
            ctx,
            json!({"type":"turn_end","message":turn_msg,"toolResults":turn_results}),
        );

        // A turn with no tool calls ends the run; `terminate` is honored only
        // when EVERY finalized result in the batch carried it (upstream rule).
        if turn.tool_calls.is_empty() || (all_terminate && !tool_results.is_empty()) {
            break;
        }
        turn_index += 1;
    }

    let run_messages = ctx.session.transcript()[run_start..].to_vec();
    // WP-802: upstream agent_end lists the run's messages starting with the
    // system message (then the user message); Rpc only.
    let wire_messages = if is_rpc {
        let mut v = vec![rpc_system_message(ctx), user_msg.clone()];
        v.extend(run_messages.iter().cloned());
        v
    } else {
        run_messages.clone()
    };
    if subscribed(ctx, "agent_end") {
        ctx.rt.fan_out(json!({"type":"agent_end","event":{"type":"agent_end","messages":run_messages.clone()}}));
    }
    ctx.log.emit(json!({"kind":"agent_end"}));
    jemit(
        ctx,
        json!({"type":"agent_end","messages":wire_messages,"willRetry":false}),
    );
    // WP-802: the client's idle gate (waitForIdle/promptAndWait) waits for
    // agent_settled after every run (Rpc only — the Json mode contract
    // ends at agent_end).
    if is_rpc {
        jemit(ctx, json!({"type":"agent_settled","aborted":false}));
    }
    Ok(())
}

/// One model call with the active driver: extension-registered model (bridge
/// stream, WP-701) → scripted fake driver → live provider. Shared by the turn
/// loop (streaming deltas) and the WP-704 summary call (no-op deltas).
async fn model_call<'a>(
    ctx: &'a Core,
    fake_driver: Option<&'a dyn ModelDriver>,
    convo: &[Value],
    mut deltas: Box<dyn FnMut(crate::model::StreamDelta) + Send + 'a>,
) -> Result<AssistantTurn, String> {
    // Upstream convertToLlm before every LLM call (prompt turns and the
    // compaction summary alike): extension providers are strict about
    // message shape and the built-in drivers must not lose context.
    let convo: Vec<Value> = convert_to_llm(convo);
    // WP-701: an extension-registered model always routes via the
    // bridge — an explicit provider selection wins over the scripted
    // fake driver and the live provider driver.
    let active = ctx.model.lock().unwrap().0.clone();
    let p = active
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mid = active
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // E5S7: the model's `inputLimits` (frozen catalog + models.json +
    // modelOverrides) — request-size + image caps, enforced at this single
    // seam every driver call passes through (typed errors, never a crash).
    // E5S7 bug round 1 (LOW 8, accepted residual — documented): limits
    // resolve from the EFFECTIVE registry only; extension-registered
    // (sidecar) models are not in it and the bridge protocol carries no
    // limit data, so caps never apply to them (plugin models ARE covered —
    // `plugins.all_models()` rides the effective registry). Structural v0
    // shape: enforcing sidecar-model caps needs the extension protocol to
    // advertise limits first — flagged for the record, not a fix-round bug.
    if let Some(limits) = ctx
        .registry()
        .resolve(&p, &mid)
        .and_then(|m| m.input_limits.as_ref())
    {
        crate::models_json::enforce_input_limits(limits, &convo).map_err(|e| e.to_string())?;
    }
    // WP-1401: a core-native models.json model is always served by the
    // core driver (D11) — E3S2: the sidecar no longer advertises or routes
    // models.json providers, this guard also covers the name-collision case
    // (an extension registers the same provider name). E3S4: kimi-coding is
    // core-owned the same way (D15) — the sidecar no longer advertises it,
    // and the guard also covers a colliding extension registration.
    let ext_model = if ctx.models_json.owner(&p, &mid).is_some()
        || (p == crate::oauth::KIMI_CODING && ctx.provider.lock().unwrap().is_some())
        || ctx.plugins.provider(&p).is_some()
    {
        None
    } else {
        ctx.rt.ext_models().get(&format!("{p}/{mid}")).cloned()
    };
    match ext_model {
        Some(model) => {
            let stream_id = uuid::Uuid::new_v4().to_string();
            // WP-1207: attach to the model's OWNING peer (before the request
            // so an early stream event cannot be dropped); no owner (the peer
            // degraded) = unavailable, as today.
            let (rx, resp) = match ctx.rt.attach_stream(&stream_id, &model) {
                Some(rx) => {
                    let resp = ctx
                        .rt
                        .request(
                            "provider_stream",
                            // E5S13 (E4S2 known limitation closed): the v0
                            // stream request carries the session id; the
                            // sidecar forwards `options` verbatim to
                            // streamSimple (temperature/toolChoice ride the
                            // same options when a producer exists — none in
                            // v0, upstream's is SDK-level).
                            json!({"streamId":stream_id,"model":model,"messages":convo,"options":{"sessionId":ctx.session.id()}}),
                        )
                        .await;
                    (rx, resp)
                }
                None => {
                    return Err("provider stream unavailable (peer degraded)".to_string());
                }
            };
            match resp {
                Decision::Response(r) if r.get("success") == Some(&json!(true)) => {
                    let mut events = Vec::new();
                    let mut rx = rx;
                    let mut text_started = false;
                    let mut text_full = String::new();
                    while let Some(line) = rx.recv().await {
                        if let Some(delta) = line.pointer("/event/delta").and_then(Value::as_str) {
                            // WP-802: the bridge streams text chunks; map them
                            // onto the StreamDelta event set (tool calls from
                            // extension models arrive in the event list, not
                            // the stream — M7 behavior unchanged).
                            if !text_started {
                                text_started = true;
                                deltas(crate::model::StreamDelta::TextStart { index: 0 });
                            }
                            text_full.push_str(delta);
                            deltas(crate::model::StreamDelta::TextDelta {
                                index: 0,
                                delta: delta.to_string(),
                            });
                        }
                        let is_terminal = line
                            .get("event")
                            .and_then(|e| e.get("type"))
                            .and_then(Value::as_str)
                            .is_some_and(|t| t == "done" || t == "error");
                        events.push(line.get("event").cloned().unwrap_or(Value::Null));
                        if is_terminal {
                            if text_started {
                                deltas(crate::model::StreamDelta::TextEnd {
                                    index: 0,
                                    content: text_full.clone(),
                                });
                            }
                            break;
                        }
                    }
                    ctx.rt.detach_stream(&stream_id);
                    provider_events_to_turn(&events).map_err(|e| e.to_string())
                }
                Decision::Response(r) => {
                    ctx.rt.detach_stream(&stream_id);
                    Err(r
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("provider_stream rejected")
                        .to_string())
                }
                Decision::Unavailable => {
                    ctx.rt.detach_stream(&stream_id);
                    Err("provider stream unavailable (sidecar degraded)".to_string())
                }
            }
        }
        None => match fake_driver {
            Some(d) => d.complete(&convo, deltas).await.map_err(|e| e.to_string()),
            None => {
                // E5S5 slice 1: no scenario fake (a real run) — the active
                // provider driver takes the driver slot, so compaction
                // summarization (and the fake fallback) work on real models.
                let drv = ctx.provider.lock().unwrap().clone();
                match drv.as_ref() {
                    Some(ProviderDriver::OpenAi(d)) => {
                        d.complete(&convo, deltas).await.map_err(|e| e.to_string())
                    }
                    Some(ProviderDriver::Anthropic(d)) => {
                        d.complete(&convo, deltas).await.map_err(|e| e.to_string())
                    }
                    Some(ProviderDriver::Google(d)) => {
                        d.complete(&convo, deltas).await.map_err(|e| e.to_string())
                    }
                    Some(ProviderDriver::Bedrock(d)) => {
                        d.complete(&convo, deltas).await.map_err(|e| e.to_string())
                    }
                    Some(ProviderDriver::Mistral(d)) => {
                        d.complete(&convo, deltas).await.map_err(|e| e.to_string())
                    }
                    Some(ProviderDriver::Responses(d)) => {
                        d.complete(&convo, deltas).await.map_err(|e| e.to_string())
                    }
                    Some(ProviderDriver::SystemOne(d)) => {
                        d.complete(&convo, deltas).await.map_err(|e| e.to_string())
                    }
                    Some(ProviderDriver::Plugin(d)) => {
                        d.complete(&convo, deltas).await.map_err(|e| e.to_string())
                    }
                    None => {
                        // E5S5 slice 1: a fake-model run (no provider) —
                        // the summary call gets an echo-mode fake, so
                        // `/compact` works deterministically in fake runs.
                        // (The auto path's scripted runs pass their own
                        // fake with the scenario `compact_summary` via the
                        // fake_driver slot; the manual path always takes
                        // this branch.)
                        let echo = FakeDriver::echo_mode(crate::model::DEFAULT_COMPACT_SUMMARY);
                        echo.complete(&convo, deltas)
                            .await
                            .map_err(|e| e.to_string())
                    }
                }
            }
        },
    }
}

/// WP-704: the run's compaction settings — the scenario `compact` override
/// (window, reserve, keep) wins; else the bundled registry's contextWindow
/// with the upstream defaults (the settings `compaction` knobs — E5S21 —
/// override the defaults; an explicit `enabled: false` turns auto-
/// compaction off). Models without a catalog contextWindow (like the fake)
/// keep auto-compaction off without the override.
fn compaction_settings(ctx: &Core) -> Option<(u64, u64, u64)> {
    if let Some(o) = ctx.compact_override {
        return Some(o);
    }
    // WP10/E5S3: the runtime `set_auto_compaction` switch (the scenario
    // override above still wins — it is the test knob).
    if !ctx
        .auto_compaction
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return None;
    }
    let settings = ctx.compaction_settings.clone();
    if matches!(settings.as_ref().and_then(|s| s.enabled), Some(false)) {
        return None;
    }
    let active = ctx.model.lock().unwrap().0.clone();
    let p = active
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mid = active
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let window = ctx.registry().resolve(&p, &mid)?.context_window?;
    Some((
        window,
        settings
            .as_ref()
            .and_then(|s| s.reserve_tokens)
            .unwrap_or(crate::session::DEFAULT_RESERVE_TOKENS),
        settings
            .as_ref()
            .and_then(|s| s.keep_recent_tokens)
            .unwrap_or(crate::session::DEFAULT_KEEP_RECENT_TOKENS),
    ))
}

/// WP-704: the upstream Usage shape {input,output,cacheRead,cacheWrite} from
/// an extension-supplied compaction (None when absent or malformed).
fn extract_compaction_usage(v: Option<&Value>) -> Option<crate::model::Usage> {
    let v = v?;
    let f = |k: &str| v.get(k).and_then(Value::as_u64);
    let (Some(input), Some(output), Some(cache_read), Some(cache_write)) =
        (f("input"), f("output"), f("cacheRead"), f("cacheWrite"))
    else {
        return None;
    };
    Some(crate::model::Usage {
        input,
        output,
        cache_read,
        cache_write,
    })
}

/// WP-704: the `session_compact_failed` F&F event (gated on ready.events).
/// v0: no AbortSignal exists, so `aborted` is always false; an extension
/// cancel is reported without an `errorMessage`.
fn fire_compact_failed(
    ctx: &Core,
    reason: &str,
    error_message: Option<&str>,
    from_extension: bool,
) {
    if !subscribed(ctx, "session_compact_failed") {
        return;
    }
    let mut event = json!({"type":"session_compact_failed","reason":reason,"aborted":false,"willRetry":false,"fromExtension":from_extension});
    if let Some(e) = error_message {
        event["errorMessage"] = json!(e);
    }
    ctx.rt
        .fan_out(json!({"type":"session_compact_failed","event":event}));
}

/// WP-704: one compaction attempt. `session_before_compact` decision →
/// cancel (turn proceeds uncompacted) | extension summary (fromHook, no LLM
/// call) | LLM summary via the SAME active driver (verbatim prompts, no
/// toolsAdded, no message_start/end broadcast, no model_delta, no usage
/// session entry). On success: append_compaction + `session_compact` F&F.
/// A summary response with tool calls fails with a typed message (v0: the
/// drivers do not surface stopReason, so a length stop is not detectable).
/// E5S5 slice 1: `/compact` (upstream `compact()`, manual reason) — the
/// SAME preparation/prompts/`CompactionEntry` semantics as the auto path,
/// minus the threshold gate (the user asked for it); the outcome is
/// reported as a transcript system line.
/// WP10/E5S3: why a manual compaction cannot run. The RPC `compact` maps
/// the first two to the upstream typed-error strings (in `agent_task`);
/// the TUI keeps its own transcript lines (`compact_on_demand`).
pub(crate) enum CompactFail {
    /// The session is too small to summarize (upstream: "Nothing to compact
    /// (session too small)").
    TooSmall,
    /// The last entry is already a compaction (upstream: "Already compacted").
    AlreadyCompacted,
    Other(String),
}

/// WP10/E5S3: the manual-compaction outcome — the upstream
/// `CompactionResult` JSON (the RPC `compact` response data) plus the
/// entry id + token counts the TUI outcome line needs.
pub(crate) struct CompactOutcome {
    pub result: Value,
    pub entry_id: String,
    pub tokens_before: u64,
    pub tokens_after: u64,
}

/// WP10/E5S3: the shared manual-compaction run — the RPC `compact` and the
/// TUI `/compact` both go through here (one behavior, two front doors; no
/// divergence). Prepares, runs the summarization and reads the persisted
/// compaction entry back into the upstream result shape.
async fn compact_run(
    ctx: &Core,
    instructions: Option<&str>,
) -> Result<CompactOutcome, CompactFail> {
    let keep = ctx
        .compaction_settings
        .as_ref()
        .and_then(|s| s.keep_recent_tokens)
        .unwrap_or(crate::session::DEFAULT_KEEP_RECENT_TOKENS);
    let entries = ctx.session.entries();
    let system_msg = json!({"role":"system","content":"","toolsAdded":merged_tool_defs(ctx),"timestamp":now_ms()});
    let Some(pre) = crate::session::prepare_compaction(&entries, &system_msg, keep) else {
        // Upstream: "Already compacted" / too small to summarize.
        let already = entries
            .last()
            .and_then(|e| e.get("type"))
            .and_then(Value::as_str)
            == Some("compaction");
        return Err(if already {
            CompactFail::AlreadyCompacted
        } else {
            CompactFail::TooSmall
        });
    };
    ctx.log
        .emit_tui(json!({"kind":"system","text":"compacting the session context..."}));
    let pre = apply_compact_instructions(&pre, instructions);
    let entries_before = ctx.session.entries().len();
    let err = run_compaction(ctx, None, &system_msg, &pre, "manual").await;
    let entries_after = ctx.session.entries();
    // The outcome is a NEW entry in the appended range — not "last": an
    // in-process core-ext session_compact handler runs inline in the
    // fan_out below the append and may append its own entry, dislodging
    // the compaction entry from last() (a false "failed" line).
    let appended = entries_after.len() > entries_before
        && entries_after[entries_before..]
            .iter()
            .any(|e| e.get("type").and_then(Value::as_str) == Some("compaction"));
    if !appended || err.is_some() {
        // No new entry: the run failed (or an extension cancelled) —
        // run_compaction already fired compaction_failed + the extension
        // event.
        return Err(CompactFail::Other(
            err.unwrap_or_else(|| "compaction failed (no new entry)".to_string()),
        ));
    }
    let e = entries_after
        .iter()
        .rev()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("compaction"))
        .unwrap();
    let entry_id = e
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let tokens_before = e.get("tokensBefore").and_then(Value::as_u64).unwrap_or(0);
    let tokens_after =
        crate::session::estimate_context_tokens(&crate::session::project_messages(&entries_after));
    let mut result = json!({
        "summary": e.get("summary").cloned().unwrap_or(Value::Null),
        "firstKeptEntryId": e.get("firstKeptEntryId").cloned().unwrap_or(Value::Null),
        "tokensBefore": tokens_before,
        "estimatedTokensAfter": tokens_after,
        "details": {},
    });
    if let Some(u) = e.get("usage") {
        // The entry stores the four counters; the upstream Usage also
        // carries totalTokens (the cost breakdown is not persisted).
        let sum = ["input", "output", "cacheRead", "cacheWrite"]
            .iter()
            .filter_map(|k| u.get(k).and_then(Value::as_u64))
            .sum::<u64>();
        let mut usage = u.clone();
        usage["totalTokens"] = json!(sum);
        result["usage"] = usage;
    }
    Ok(CompactOutcome {
        result,
        entry_id,
        tokens_before,
        tokens_after,
    })
}

async fn compact_on_demand(ctx: &Core, instructions: Option<&str>) {
    match compact_run(ctx, instructions).await {
        Ok(o) => {
            crate::corelog::line(&format!("[core] /compact done: entry {}", o.entry_id));
            ctx.log.emit_tui(json!({"kind":"system","text":format!("compact: done — {} → ~{} context tokens (kept the most recent context)", o.tokens_before, o.tokens_after)}));
        }
        Err(CompactFail::TooSmall) => {
            let msg = "nothing to compact (session too small)";
            crate::corelog::line(&format!("[core] /compact: {msg}"));
            ctx.log
                .emit_tui(json!({"kind":"system","text":format!("compact: {msg}")}));
        }
        Err(CompactFail::AlreadyCompacted) => {
            let msg = "already compacted (no new context since the last compaction)";
            crate::corelog::line(&format!("[core] /compact: {msg}"));
            ctx.log
                .emit_tui(json!({"kind":"system","text":format!("compact: {msg}")}));
        }
        Err(CompactFail::Other(msg)) => {
            crate::corelog::line(&format!("[core] /compact: {msg}"));
            ctx.log
                .emit_tui(json!({"kind":"system","text":format!("compact: failed — {msg}")}));
        }
    }
}

/// E5S5 slice 1: the `/compact [instructions]` argument — upstream appends
/// `Additional focus: <instructions>` to the summarization base prompt.
/// (v0 keeps the instruction on the preparation via a wrapped prompt: the
/// run_compaction prompt assembly reads `pre.custom_instructions` when
/// present.)
fn apply_compact_instructions(
    pre: &crate::session::CompactionPreparation,
    instructions: Option<&str>,
) -> crate::session::CompactionPreparation {
    let Some(ins) = instructions.map(str::trim).filter(|s| !s.is_empty()) else {
        return pre.clone();
    };
    let mut p = pre.clone();
    p.custom_instructions = Some(ins.to_string());
    p
}

// =====================================================================
// E5S5 slice 2 (navigation): the session commands shared by the TUI and
// the `--mode rpc` loop — the upstream runtime-host operations
// (newSession / fork / clone / branch / setSessionName / getSessionStats)
// on pi-rust's v3 tree. Each swaps the core's session in place
// (`Session::resume_from`, the WP-609 seam) and reports the new identity
// so the TUI can re-render.
// =====================================================================

/// The transcript the TUI re-renders after an in-process session swap:
/// user + assistant messages of the projected transcript (the WP-609
/// resume filter).
pub(crate) fn session_display_msgs(session: &crate::session::Session) -> Vec<Value> {
    session
        .transcript()
        .into_iter()
        .filter(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("user") | Some("assistant")
            )
        })
        .collect()
}

/// The E5S20 status-bar usage event (per-turn shape). Re-emitted after a
/// session swap so the bar reflects the NEW session's totals.
pub(crate) fn emit_usage_event(ctx: &Core) {
    let u = *ctx.usage_total.lock().unwrap();
    let (tokens, window) = context_usage(ctx);
    ctx.log.emit_tui(json!({
        "kind": "usage",
        "input": u.input,
        "output": u.output,
        "cacheRead": u.cache_read,
        "cacheWrite": u.cache_write,
        "cost": *ctx.cost_total.lock().unwrap(),
        "cacheHit": Value::Null,
        "ctxTokens": tokens,
        "ctxWindow": window,
    }));
}

/// After a session swap: the previous session's tool override must not
/// leak in, and the cumulative usage/cost belongs to the old session
/// (the status bar + final usage event are per-session, upstream
/// getSessionStats semantics).
fn post_session_swap(ctx: &Core) {
    reset_active_tools(ctx);
    *ctx.usage_total.lock().unwrap() = crate::model::Usage::default();
    *ctx.cost_total.lock().unwrap() = 0.0;
    emit_usage_event(ctx);
}

/// A session swap (new / fork / clone) while a turn is in flight would
/// redirect the running turn's reply into the NEW file (orphaning it —
/// its parent stays in the old file; upstream aborts+settles the active
/// run into the OLD session first, and v0 has no abort primitive).
/// Refuse with the typed error naming the blocked action; the in-flight
/// turn keeps settling into the current file. Covers both the RPC and
/// the TUI call sites (they all funnel through the apply functions).
fn session_swap_blocked(ctx: &Core, action: &str) -> Result<(), String> {
    if ctx.run_active.load(std::sync::atomic::Ordering::SeqCst) {
        Err(format!("cannot {action} while a turn is in progress"))
    } else {
        Ok(())
    }
}

/// E5S12 bug round 1: the session-swap paths (new/fork/clone/import)
/// derive the new file's dir from the CURRENT session's path parent. An
/// in-memory (`--no-session`) session carries the `:memory:` sentinel,
/// whose parent is `""` — the process CWD — so the swap would write
/// `<ts>_<uuid>.jsonl` into the user's current directory, breaking the
/// "no file is ever written" contract. Upstream keeps in-memory sessions
/// file-less even across newSession (`persist=false`); pi-rust's swap
/// paths are file-based, so refuse with a typed error instead
/// (documented in docs/cli-reference.md).
fn session_swap_needs_file(ctx: &Core, action: &str) -> Result<(), String> {
    if ctx.session.is_in_memory() {
        Err(format!(
            "cannot {action}: the session is in-memory (--no-session) — a session swap writes a new session file"
        ))
    } else {
        Ok(())
    }
}

/// Upstream `switchSession` (the RPC `switch_session` half): load a different
/// session file and swap the active session onto it in place (the WP-609
/// `resume_from` seam — the load validates and migrates v1/v2 like every
/// other open path). A run in flight blocks the swap (v0 has no abort
/// primitive — the same gate as new/fork/clone). Returns the new session id.
pub(crate) fn session_switch_apply(ctx: &Core, path: &str) -> Result<String, String> {
    session_swap_blocked(ctx, "switch session")?;
    let p = std::path::Path::new(path);
    if !p.is_file() {
        return Err(format!("session file not found: {path}"));
    }
    ctx.session.resume_from(p).map_err(|e| e.to_string())?;
    post_session_swap(ctx);
    Ok(ctx.session.id())
}

/// Upstream `newSession` (the `/new` + RPC `new_session` half): a NEW
/// session file next to the current one (same dir, same cwd — v0: the
/// sessionDir IS the current file's directory; an explicit
/// `--session-file` path lands its sibling there). The model, thinking
/// level and settings are live runtime state and carry over (upstream
/// newSession re-creates the runtime against the same settings). The
/// `parentSession` header field stays unset (upstream: only explicit
/// `newSession({parentSession})` sets it — the RPC field is accepted and
/// ignored in v0). Returns the new session id.
pub(crate) fn session_new_apply(ctx: &Core) -> Result<String, String> {
    session_swap_blocked(ctx, "start a new session")?;
    session_swap_needs_file(ctx, "start a new session")?;
    let cwd = ctx.session.cwd.lock().unwrap().clone();
    let path = ctx.session.path();
    let dir = path
        .parent()
        .ok_or_else(|| "session file has no parent dir".to_string())?;
    let ts = crate::session::now_iso().replace(':', "-");
    let new_path = dir.join(format!("{ts}_{}.jsonl", uuid::Uuid::new_v4()));
    crate::session::Session::create(new_path.clone(), &cwd).map_err(|e| e.to_string())?;
    ctx.session
        .resume_from(&new_path)
        .map_err(|e| e.to_string())?;
    post_session_swap(ctx);
    Ok(ctx.session.id())
}

/// Upstream `runtimeHost.fork(entryId)` (the `/fork` + RPC `fork` half):
/// the entry must be a USER message; the new session file holds the
/// active path up to the entry's PARENT (forking BEFORE the message),
/// and the entry's text is returned so the UI can re-arm it in the
/// editor (upstream `selectedText`). Returns (new session id, text,
/// display messages of the forked path).
pub(crate) fn session_fork_apply(
    ctx: &Core,
    entry_id: &str,
) -> Result<(String, String, Vec<Value>), String> {
    session_swap_blocked(ctx, "fork")?;
    session_swap_needs_file(ctx, "fork")?;
    let entries = ctx.session.entries();
    let entry = entries
        .iter()
        .find(|e| e.get("id").and_then(Value::as_str) == Some(entry_id))
        .ok_or_else(|| "Invalid entry ID for forking".to_string())?;
    if entry.get("type").and_then(Value::as_str) != Some("message")
        || entry["message"].get("role").and_then(Value::as_str) != Some("user")
    {
        return Err("Invalid entry ID for forking".into());
    }
    let text = crate::session::extract_text(&entry["message"]);
    let parent = entry
        .get("parentId")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty());
    let new_path = ctx
        .session
        .branched_session(parent)
        .map_err(|e| e.to_string())?;
    ctx.session
        .resume_from(&new_path)
        .map_err(|e| e.to_string())?;
    post_session_swap(ctx);
    Ok((ctx.session.id(), text, session_display_msgs(&ctx.session)))
}

/// Upstream `runtimeHost.fork(leafId, {position: "at"})` (the `/clone` +
/// RPC `clone` half): a whole-copy sibling session at the current
/// position. Returns the new session id.
pub(crate) fn session_clone_apply(ctx: &Core) -> Result<String, String> {
    session_swap_blocked(ctx, "clone")?;
    session_swap_needs_file(ctx, "clone")?;
    // Upstream: no leaf yet → the typed error, not an empty clone.
    if ctx.session.leaf_id().is_none() {
        return Err("Cannot clone session: no current entry selected".into());
    }
    let new_path = ctx.session.cloned_session().map_err(|e| e.to_string())?;
    ctx.session
        .resume_from(&new_path)
        .map_err(|e| e.to_string())?;
    post_session_swap(ctx);
    Ok(ctx.session.id())
}

/// Upstream `navigateTree(entryId, {summarize: false})` (the `/tree`
/// navigation half — v0: no branch summarization, no labels): move the
/// leaf to the entry (the next append branches from it) and re-project
/// the transcript. Returns (new session id, display messages).
pub(crate) fn session_navigate_apply(
    ctx: &Core,
    entry_id: &str,
) -> Result<(String, Vec<Value>), String> {
    ctx.session.branch_to(entry_id).map_err(|e| e.to_string())?;
    Ok((ctx.session.id(), session_display_msgs(&ctx.session)))
}

/// Upstream `setSessionName` (the `/name` + RPC `set_session_name`
/// half): sanitized + persisted as a `session_info` entry (upstream
/// `appendSessionInfo`: newline runs → single space, trim); the
/// `session_info_changed` fan-out keeps the extension contract (the
/// sidecar/core-ext paths emit the same event). Returns the stored name.
pub(crate) fn session_set_name_apply(ctx: &Core, name: &str) -> Result<String, String> {
    if name.trim().is_empty() {
        return Err("Session name cannot be empty".into());
    }
    ctx.session.set_name(Some(name.to_string()));
    let stored = ctx.session.name().unwrap_or_default();
    if ctx.rt.any_subscribed("session_info_changed") {
        ctx.rt
            .fan_out(json!({"type":"session_info_changed","event":{"type":"session_info_changed","name":stored}}));
    }
    Ok(stored)
}

/// The user messages available for forking (upstream
/// `getUserMessagesForForking` / RPC `get_fork_messages`): every user
/// message entry with non-empty text, in append order.
pub(crate) fn session_fork_messages(ctx: &Core) -> Vec<Value> {
    ctx.session
        .entries()
        .iter()
        .filter(|e| {
            e.get("type").and_then(Value::as_str) == Some("message")
                && e["message"].get("role").and_then(Value::as_str) == Some("user")
        })
        .filter_map(|e| {
            let text = crate::session::extract_text(&e["message"]);
            (!text.is_empty()).then(
                || json!({"entryId": e.get("id").cloned().unwrap_or(Value::Null), "text": text}),
            )
        })
        .collect()
}

/// The upstream `get_session_stats` shape (RPC `get_session_stats` + the
/// `/session` info block): identity + the full-entry counts/tokens/cost
/// (session.rs scan) + the current contextUsage (omitted without a
/// context window — upstream omits it for window-less models).
pub(crate) fn session_stats_json(ctx: &Core) -> Value {
    let s = crate::session::entry_stats(&ctx.session.entries());
    let total = s.input + s.output + s.cache_read + s.cache_write;
    let mut v = json!({
        "sessionFile": ctx.session.path().to_string_lossy(),
        "sessionId": ctx.session.id(),
        "userMessages": s.user_messages,
        "assistantMessages": s.assistant_messages,
        "toolCalls": s.tool_calls,
        "toolResults": s.tool_results,
        "totalMessages": s.total_messages,
        "tokens": {"input": s.input, "output": s.output, "cacheRead": s.cache_read, "cacheWrite": s.cache_write, "total": total},
        "cost": s.cost,
    });
    let (tokens, window) = context_usage(ctx);
    if let Some(w) = window {
        let pct = (tokens as f64 / w as f64 * 100.0).round();
        v["contextUsage"] = json!({"tokens": tokens, "contextWindow": w, "percent": pct});
    }
    v
}

/// The `/session` transcript text (upstream `handleSessionCommand` layout,
/// v0: no per-model cost breakdown / cache-waste extras).
pub(crate) fn session_info_text(ctx: &Core) -> String {
    let stats = session_stats_json(ctx);
    let t = &stats["tokens"];
    let mut out = String::from("Session Info\n\n");
    if let Some(n) = ctx.session.name().filter(|n| !n.is_empty()) {
        out.push_str(&format!("Name: {n}\n"));
    }
    out.push_str(&format!(
        "File: {}\nID: {}\n\nMessages\n",
        stats["sessionFile"], stats["sessionId"]
    ));
    out.push_str(&format!(
        "Total: {}\nUser: {}\nAssistant: {}\nTools: {} calls, {} results\n\nTokens\n",
        stats["totalMessages"],
        stats["userMessages"],
        stats["assistantMessages"],
        stats["toolCalls"],
        stats["toolResults"],
    ));
    out.push_str(&format!(
        "Input: {}\nOutput: {}\nCacheRead: {}\nCacheWrite: {}\nTotal: {}\n\n",
        t["input"], t["output"], t["cacheRead"], t["cacheWrite"], t["total"],
    ));
    out.push_str(&format!(
        "Cost: ${:.4}\n",
        stats["cost"].as_f64().unwrap_or(0.0)
    ));
    if let Some(cu) = stats.get("contextUsage") {
        out.push_str(&format!(
            "Context: {}/{} ({}%)\n",
            cu["tokens"], cu["contextWindow"], cu["percent"]
        ));
    }
    out
}

// =====================================================================
// E5S5 slice 3: session I/O — /export, /import, /share, /bug
// (upstream pin 64a15f4: session-export.ts, export-html/, session-share.ts,
// bug-report.ts; the file logic lives in crate::session_io, the runtime
// wiring — model/prompt state, the session swap — here).
// =====================================================================

/// The `/export` + RPC `export_html`/`export_jsonl` half. `format` is the
/// chosen output (the TUI picks by the argument extension — upstream
/// `handleExportCommand`: `.jsonl` → JSONL, everything else HTML); the
/// path is the resolved argument (None → the upstream default name in the
/// cwd). Returns the written file path.
pub(crate) fn session_export_apply(
    ctx: &Core,
    format: &str,
    path: Option<String>,
) -> Result<std::path::PathBuf, String> {
    let out = path.as_ref().map(std::path::Path::new);
    match format {
        "jsonl" => crate::session_io::export_jsonl(&ctx.session, out).map_err(|e| e.to_string()),
        _ => {
            // The upstream `SessionData` presentation fields: the current
            // system prompt + the model-visible tool schemas.
            let (system_prompt, _) = run_prompt_parts(ctx);
            let tools = merged_tool_defs(ctx);
            let extra = json!({"systemPrompt": system_prompt, "tools": tools});
            crate::session_io::export_html(&ctx.session, out, Some(&extra))
                .map_err(|e| e.to_string())
        }
    }
}

/// The `/import` + RPC `import_session` half — upstream
/// `runtimeHost.importFromJsonl`: copy the file into the current session's
/// directory (basename kept; an existing name gets the upstream `-1`,
/// `-2`, … suffix — never an overwrite; a source already in the store dir
/// is reused in place), then open the copy — the load validates (typed
/// errors naming the file + the problem), auto-migrates v1/v2 files to v3
/// (rewriting the copy — upstream `_loadEntries`), and the active session
/// swaps to it (the file becomes resumable/continuable; the source file
/// itself is never touched). A failed open drops the copy (the store is
/// unchanged). Returns (new session id, name, display messages).
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    // File identity, not string equality: macOS resolves temp dirs through
    // a symlink (`/var` → `/private/var`), so the same file can arrive as
    // two path strings.
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

pub(crate) fn session_import_apply(
    ctx: &Core,
    input: &str,
) -> Result<(String, Option<String>, Vec<Value>), String> {
    session_swap_blocked(ctx, "import")?;
    session_swap_needs_file(ctx, "import")?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let p = std::path::Path::new(input);
    let src = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    if !src.is_file() {
        return Err(format!("Session file not found: {}", src.display()));
    }
    let cur = ctx.session.path();
    let store_dir = cur
        .parent()
        .ok_or_else(|| "session file has no parent dir".to_string())?;
    let base = src
        .file_name()
        .ok_or_else(|| format!("cannot import {}: no file name", src.display()))?;
    let mut dest = store_dir.join(base);
    let mut suffix = 1usize;
    while !same_file(&dest, &src) && dest.exists() {
        let lossy = base.to_string_lossy();
        let (name, ext) = match lossy.rsplit_once('.') {
            Some((n, e)) => (n.to_string(), format!(".{e}")),
            None => (lossy.into_owned(), String::new()),
        };
        dest = store_dir.join(format!("{name}-{suffix}{ext}"));
        suffix += 1;
    }
    let in_place = same_file(&dest, &src);
    if !in_place {
        std::fs::copy(&src, &dest)
            .map_err(|e| format!("copying {} to {}: {e}", src.display(), dest.display()))?;
    }
    if let Err(e) = ctx.session.resume_from(&dest) {
        // The import did not happen: drop the copy so a retry leaves no
        // stray file (upstream rmSync), the store is unchanged.
        if !in_place {
            let _ = std::fs::remove_file(&dest);
        }
        return Err(e.to_string());
    }
    post_session_swap(ctx);
    Ok((
        ctx.session.id(),
        ctx.session.name(),
        session_display_msgs(&ctx.session),
    ))
}

/// The `/share` + RPC `share_session` half — upstream `shareSession`, the
/// local part: the share JSONL (branch + the trailing `pi.share` entry
/// with system prompt + tool schemas) and the HTML export, written to a
/// `pi-share-<uuid>` temp dir. v0 gap: the hosted upload (Radius gateway,
/// `gh gist` fallback) needs a service — the artifacts stay on disk and
/// the user shares them manually. Returns (dir, the v0 note).
pub(crate) fn session_share_apply(ctx: &Core) -> Result<(std::path::PathBuf, String), String> {
    let dir = std::env::temp_dir().join(format!("pi-share-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let (system_prompt, _) = run_prompt_parts(ctx);
    let tools = merged_tool_defs(ctx);
    let jsonl = dir.join("session.jsonl");
    std::fs::write(
        &jsonl,
        crate::session_io::share_jsonl(&ctx.session, system_prompt.clone(), tools.clone()),
    )
    .map_err(|e| format!("writing {}: {e}", jsonl.display()))?;
    let html = dir.join("session.html");
    crate::session_io::export_html(
        &ctx.session,
        Some(std::path::Path::new(&html)),
        Some(&json!({"systemPrompt": system_prompt, "tools": tools})),
    )
    .map_err(|e| e.to_string())?;
    let note =
        "v0: no hosted share (Radius gateway / GitHub gist) — share the files above manually"
            .to_string();
    Ok((dir, note))
}

/// The `/bug` + RPC `bug_report` half — upstream `reportBug`, the local
/// part: the report content (upstream `collectBugReportMetadata` /
/// `collectBugReportDiagnostics` shape: version + environment, model +
/// thinking level, session identity + stats, failed assistant turns)
/// plus the transcript (v0: always included — upstream asks
/// interactively), written to `pi-bug-report-<id>.md` in the cwd and
/// recorded in the session as a `pi.bug-report` custom entry (upstream
/// `recordInSession`). v0 gaps: no zip archive, no upload (no issue
/// tracker posting), no model-written summary. Returns (path, report id).
pub(crate) fn session_bug_report_apply(
    ctx: &Core,
    hint: Option<String>,
) -> Result<(std::path::PathBuf, String), String> {
    let id = uuid::Uuid::now_v7().to_string();
    let now = crate::session::now_iso();
    let hint = hint.map(|h| h.trim().to_string()).filter(|h| !h.is_empty());
    let entries = ctx.session.entries();
    let stats = crate::session::entry_stats(&entries);
    let (model, thinking) = ctx.model.lock().unwrap().clone();
    let mut out = String::new();
    out.push_str("# pi-rust bug report\n\n");
    out.push_str(&format!("- Report ID: {id}\n- Created: {now}\n"));
    if let Some(h) = &hint {
        out.push_str(&format!("\n## Description\n\n{h}\n"));
    }
    out.push_str("\n## Environment\n\n");
    out.push_str(&format!(
        "- pi-rust version: {}\n- platform: {}\n- arch: {}\n\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str("## Model\n\n");
    out.push_str(&format!(
        "- provider: {}\n- model: {}\n- thinking level: {}\n\n",
        model.get("provider").and_then(Value::as_str).unwrap_or("?"),
        model.get("id").and_then(Value::as_str).unwrap_or("?"),
        thinking.as_deref().unwrap_or("default")
    ));
    out.push_str("## Session\n\n");
    if let Some(n) = ctx.session.name().filter(|n| !n.is_empty()) {
        out.push_str(&format!("- name: {n}\n"));
    }
    out.push_str(&format!(
        "- id: {}\n- file: {}\n- cwd: {}\n- messages: {} ({} user, {} assistant)\n- tokens: {} ({} in, {} out, {} cache read, {} cache write)\n- cost: ${:.4}\n\n",
        ctx.session.id(),
        ctx.session.path().display(),
        ctx.session.cwd.lock().unwrap(),
        stats.total_messages,
        stats.user_messages,
        stats.assistant_messages,
        stats.input + stats.output + stats.cache_read + stats.cache_write,
        stats.input, stats.output, stats.cache_read, stats.cache_write,
        stats.cost
    ));
    // Upstream `collectBugReportDiagnostics`: the failed assistant turns
    // (error/aborted stop or an errorMessage) without conversation content.
    out.push_str("## Diagnostics (failed assistant turns)\n\n");
    let mut failed = 0;
    for e in &entries {
        if e.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let m = e.get("message").cloned().unwrap_or(Value::Null);
        if m.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let stop = m
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !(stop == "error" || stop == "aborted" || m.get("errorMessage").is_some()) {
            continue;
        }
        failed += 1;
        out.push_str(&format!(
            "- entry {} ({}): stopReason={}, provider={}/{}\n",
            e.get("id").and_then(Value::as_str).unwrap_or("?"),
            e.get("timestamp").and_then(Value::as_str).unwrap_or("?"),
            stop,
            m.get("provider").and_then(Value::as_str).unwrap_or("?"),
            m.get("model").and_then(Value::as_str).unwrap_or("?"),
        ));
        if let Some(err) = m.get("errorMessage").and_then(Value::as_str) {
            out.push_str(&format!("  error: {err}\n"));
        }
    }
    if failed == 0 {
        out.push_str("(none)\n");
    }
    // The transcript (v0: always included; upstream includes the session
    // JSONL when the user opts in).
    out.push_str("\n## Transcript\n\n");
    for e in ctx.session.chain() {
        out.push_str(&bug_report_entry_line(&e));
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let path = cwd.join(format!("pi-bug-report-{id}.md"));
    std::fs::write(&path, out).map_err(|e| format!("writing {}: {e}", path.display()))?;
    // Upstream `recordInSession`: the `pi.bug-report` custom entry.
    ctx.session
        .append_entry(json!({"customType":"pi.bug-report","data":{
            "id": id,
            "createdAt": now,
            "hint": hint,
            "sessionIncluded": true,
            "summaryIncluded": false,
            "delivery": "file",
            "path": path.to_string_lossy(),
        }}));
    Ok((path, id))
}

/// One transcript line for the bug report (the readable form of an entry).
fn bug_report_entry_line(e: &Value) -> String {
    match e.get("type").and_then(Value::as_str) {
        Some("message") => {
            let m = e.get("message").cloned().unwrap_or(Value::Null);
            let role = m.get("role").and_then(Value::as_str).unwrap_or_default();
            let mut out = format!("[{role}] ");
            match role {
                "assistant" => {
                    if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                        for b in blocks {
                            match b.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                                        if !out.ends_with(' ') {
                                            out.push(' ');
                                        }
                                        out.push_str(t);
                                        out.push('\n');
                                    }
                                }
                                Some("toolCall") => {
                                    out.push_str(&format!(
                                        "  toolCall {}: {}\n",
                                        b.get("name").and_then(Value::as_str).unwrap_or_default(),
                                        b.get("input").cloned().unwrap_or(Value::Null)
                                    ));
                                }
                                _ => {}
                            }
                        }
                    }
                    if m.get("stopReason").and_then(Value::as_str) != Some("stop") {
                        out.push_str(&format!(
                            "  stopReason={:?}\n",
                            m.get("stopReason").and_then(Value::as_str)
                        ));
                    }
                }
                "toolResult" => {
                    out.push_str(&format!(
                        "({}) {}",
                        m.get("toolName")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                        crate::session::extract_text(&m)
                    ));
                    out.push('\n');
                }
                _ => {
                    out.push_str(&crate::session::extract_text(&m));
                    out.push('\n');
                }
            }
            out
        }
        Some("compaction") => format!(
            "[compaction] {}\n",
            e.get("summary").and_then(Value::as_str).unwrap_or_default()
        ),
        Some("branch_summary") => format!(
            "[branch_summary] {}\n",
            e.get("summary").and_then(Value::as_str).unwrap_or_default()
        ),
        Some("model_change") => format!(
            "[model_change] {}/{}\n",
            e.get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            e.get("modelId").and_then(Value::as_str).unwrap_or_default()
        ),
        Some("thinking_level_change") => format!(
            "[thinking_level_change] {}\n",
            e.get("thinkingLevel")
                .and_then(Value::as_str)
                .unwrap_or_default()
        ),
        Some("custom_message") => format!(
            "[{}] {}\n",
            e.get("customType")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            crate::session::extract_text(e)
        ),
        Some(t) => format!("[{t}]\n"),
        None => String::new(),
    }
}

async fn run_compaction(
    ctx: &Core,
    fake_driver: Option<&dyn ModelDriver>,
    system_msg: &Value,
    pre: &crate::session::CompactionPreparation,
    reason: &str,
) -> Option<String> {
    // WP10/E5S3: the `get_state.isCompacting` flag — the single choke point
    // for manual and automatic compaction alike.
    ctx.is_compacting
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let out = run_compaction_inner(ctx, fake_driver, system_msg, pre, reason).await;
    ctx.is_compacting
        .store(false, std::sync::atomic::Ordering::SeqCst);
    out
}

async fn run_compaction_inner(
    ctx: &Core,
    fake_driver: Option<&dyn ModelDriver>,
    system_msg: &Value,
    pre: &crate::session::CompactionPreparation,
    reason: &str,
) -> Option<String> {
    {
        let mut from_hook = false;
        let mut summary: Option<String> = None;
        let mut first_kept = pre.first_kept_entry_id.clone();
        let mut tokens_before = pre.tokens_before;
        let mut usage: Option<crate::model::Usage> = None;

        // session_before_compact decision (gated on ready.events).
        if subscribed(ctx, "session_before_compact") {
            let event = json!({"type":"session_before_compact",
                "preparation":{"reason":reason,"willRetry":false},
                "branchEntries":pre.messages_to_summarize});
            let req = json!({"event":event});
            let data = decision_data(
                ctx,
                ctx.rt.decision("session_before_compact", req.clone()).await,
                "session_before_compact",
                &req,
                &Value::Null,
            );
            if data.get("cancel").and_then(Value::as_bool) == Some(true) {
                // Abort compaction; the turn proceeds uncompacted.
                crate::corelog::line("[core] compaction cancelled by session_before_compact");
                ctx.log.emit(json!({"kind":"compaction_failed","reason":reason,"cancelled":true,"fromExtension":false}));
                fire_compact_failed(ctx, reason, None, false);
                return Some("cancelled by session_before_compact".to_string());
            }
            if let Some(c) = data.get("compaction") {
                match c.get("summary").and_then(Value::as_str).map(str::to_string) {
                    Some(s) => {
                        // Extension-supplied summary: fromHook=true, skip the
                        // LLM call, use its firstKeptEntryId/tokensBefore when given.
                        from_hook = true;
                        summary = Some(s);
                        if let Some(fk) = c.get("firstKeptEntryId").and_then(Value::as_str) {
                            first_kept = fk.to_string();
                        }
                        if let Some(tb) = c.get("tokensBefore").and_then(Value::as_u64) {
                            tokens_before = tb;
                        }
                        usage = extract_compaction_usage(c.get("usage"));
                    }
                    None => {
                        let err =
                            "session_before_compact returned a compaction without a summary string";
                        crate::corelog::line(&format!("[core] {err}"));
                        ctx.log.emit(json!({"kind":"compaction_failed","reason":reason,"error":err,"fromExtension":true}));
                        fire_compact_failed(ctx, reason, Some(err), true);
                        return Some(err.to_string());
                    }
                }
            }
        }

        let summary = match summary {
            Some(s) => s,
            None => {
                // LLM summary: the SAME active driver, conversation =
                // [system SUMMARIZATION_SYSTEM_PROMPT (no toolsAdded), user
                // "<conversation>…</conversation>" (+ <previous-summary>)].
                // E5S5 slice 1: the `/compact [instructions]` argument
                // (upstream: `Additional focus: <instructions>`).
                let mut base_prompt = pre
                    .previous_summary
                    .as_ref()
                    .map(|_| crate::session::UPDATE_SUMMARIZATION_PROMPT)
                    .unwrap_or(crate::session::SUMMARIZATION_PROMPT)
                    .to_string();
                if let Some(ins) = &pre.custom_instructions {
                    let mut with_focus = base_prompt.clone();
                    with_focus.push_str(&format!("\n\nAdditional focus: {ins}"));
                    base_prompt = with_focus;
                }
                let mut prompt_text = format!(
                    "<conversation>\n{}\n</conversation>\n\n",
                    crate::session::serialize_conversation(&pre.messages_to_summarize)
                );
                if let Some(prev) = &pre.previous_summary {
                    prompt_text.push_str(&format!(
                        "<previous-summary>\n{prev}\n</previous-summary>\n\n"
                    ));
                }
                prompt_text.push_str(&base_prompt);
                let convo = vec![
                    json!({"role":"system","content":crate::session::SUMMARIZATION_SYSTEM_PROMPT,"timestamp":now_ms()}),
                    json!({"role":"user","content":[{"type":"text","text":prompt_text}],"timestamp":crate::session::now_iso()}),
                ];
                match model_call(ctx, fake_driver, &convo, Box::new(|_| {})).await {
                    Ok(turn) => {
                        if !turn.tool_calls.is_empty() {
                            let err = "Summarization attempted to call a tool";
                            crate::corelog::line(&format!("[core] {err}"));
                            ctx.log.emit(json!({"kind":"compaction_failed","reason":reason,"error":err,"fromExtension":false}));
                            fire_compact_failed(ctx, reason, Some(err), false);
                            return Some(err.to_string());
                        }
                        usage =
                            (turn.usage != crate::model::Usage::default()).then_some(turn.usage);
                        turn.text.unwrap_or_default()
                    }
                    Err(msg) => {
                        crate::corelog::line(&format!("[core] summarization failed: {msg}"));
                        ctx.log.emit(json!({"kind":"compaction_failed","reason":reason,"error":msg,"fromExtension":false}));
                        fire_compact_failed(ctx, reason, Some(&msg), false);
                        return Some(msg);
                    }
                }
            }
        };

        // Persist the upstream-shaped entry, then the events.
        let entry_id = ctx.session.append_compaction(
            reason,
            &summary,
            &first_kept,
            tokens_before,
            usage.as_ref(),
            from_hook,
            Some(system_msg),
        );
        let file_entry = ctx
            .session
            .entries()
            .into_iter()
            .find(|e| e.get("id").and_then(Value::as_str) == Some(entry_id.as_str()))
            .unwrap_or(Value::Null);
        ctx.log.emit(
            json!({"kind":"compaction","summary":summary,"firstKeptEntryId":first_kept,
            "tokensBefore":tokens_before,"fromExtension":from_hook,"reason":reason}),
        );
        if subscribed(ctx, "session_compact") {
            ctx.rt.fan_out(json!({"type":"session_compact","event":{"type":"session_compact",
                "compactionEntry":file_entry,"fromExtension":from_hook,"reason":reason,"willRetry":false}}));
        }
        crate::corelog::line(&format!(
            "[core] compacted: entry {entry_id} (tokens_before={tokens_before}, from_hook={from_hook})"
        ));
    }
    None
}

/// Full transcript for `context_with_system`: leading system message (prompt +
/// tool declarations), custom messages from before_agent_start, then the
/// session transcript. Degraded: extension tools are dropped from the set.
/// Model tool set: built-ins merged with `ready.tools` via the upstream
/// precedence (extension tools shadow built-ins by name). Degraded: extension
/// tools are dropped from the set.
pub(crate) fn merged_tool_defs(ctx: &Core) -> Vec<Value> {
    // E3S3: the core's `direct`-exposure MCP tools join the model's set
    // (upstream naming/schemas); sidecar extension tools still shadow on a
    // name collision (upstream override semantics).
    // E5S4: the full built-in registry (the eight) is the FILTER TARGET —
    // the active-set override (core-ext `set_active_tools`) and the startup
    // tool selection (`defaultTools`/`--tools`/`--exclude-tools`/
    // `--no-tools`/`--no-builtin-tools`) decide what the model sees. The
    // default (no selection) shows the upstream four built-ins; MCP and
    // extension tools are active unless the selection filters them.
    let sel = &*ctx.tool_selection;
    let mcp = ctx.mcp.declared_tools();
    let mcp_names: std::collections::HashSet<String> = mcp
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    let defs = tools::merge_with_extensions(tools::schemas(), mcp);
    // WP-1207: the model-visible extension tools — merged across ALL running
    // peers in architecture order (degraded peers' tools dropped, name
    // collisions: the later peer's tool is dropped + logged).
    let ext = ctx.rt.model_tools();
    let defs = tools::merge_with_extensions(defs, ext);
    // WP11/E5S14: the embedder's in-process tools (upstream `customTools`)
    // join the model's set — they pass through the exclusion filter and the
    // active-set selection below like any other tool (a non-builtin name
    // falls into the `ext_active` branch; a builtin name shadows it).
    let custom: Vec<Value> = ctx
        .custom_tools
        .lock()
        .unwrap()
        .iter()
        .map(|t| json!({"name": t.name, "description": t.description, "parameters": t.parameters}))
        .collect();
    let defs = tools::merge_with_extensions(defs, custom);
    // E5S4 part 2: `--exclude-tools` removes tools from the registry
    // entirely (upstream `_isAllowedTool`'s exclude check — built-ins,
    // MCP, extension alike).
    let defs = if sel.exclude.is_none() {
        defs
    } else {
        defs.into_iter()
            .filter(|t| {
                t.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| !sel.excluded(n))
            })
            .collect()
    };
    // E5S17: the core-native `codemode` (upstream: the built-in extension,
    // registered INACTIVE — model-only, `defaultActive: false`). It joins the
    // registry universe here and is declared only when the startup selection
    // or the active-set override names it (the filter below / `filter_active_
    // tool_defs`). Its description lists the callable tools (this set — which
    // does not yet include codemode); `codemode.inlineBudget` caps the tool
    // sections (estimated tokens, chars/4); unset → the upstream default
    // (`codemode::DEFAULT_INLINE_BUDGET`, 3000 — the budget is always applied).
    let inline_budget = ctx
        .codemode_settings
        .as_ref()
        .and_then(|c| c.inline_budget)
        .map(|b| b as usize);
    let codemode_desc = crate::codemode::description(&defs, true, inline_budget);
    let mut defs = defs;
    defs.push(crate::codemode::definition(&codemode_desc));
    // WP-1216: the core extension's active tool override (the
    // `set_active_tools` v1 slot) — the model's declarations are filtered
    // by the set (upstream `getActiveTools` semantics: the active set
    // decides what the model sees; unknown names match nothing).
    let Some(names) = ctx.active_tools.lock().unwrap().clone() else {
        // The startup selection: the selected built-ins + MCP/extension
        // tools the allowlists keep (upstream `initialActiveToolNames` /
        // `_isAllowedTool`).
        return defs
            .into_iter()
            .filter(|t| {
                let n = t.get("name").and_then(Value::as_str);
                n.is_some_and(|n| {
                    if n == crate::codemode::CODEMODE_TOOL_NAME {
                        // Upstream: registered inactive; declared only when
                        // the selection names it (`--tools codemode` /
                        // `defaultTools`).
                        sel.builtins.iter().any(|b| b == n)
                    } else if tools::is_builtin(n) {
                        sel.builtins.iter().any(|b| b == n)
                    } else if mcp_names.contains(n) {
                        sel.mcp_active(n)
                    } else {
                        sel.ext_active(n)
                    }
                })
            })
            .collect();
    };
    filter_active_tool_defs(defs, &names)
}

/// The core extension's active-tool override (the `set_active_tools`
/// slot, WP-1216) — the model's tool declarations are filtered by the
/// set (upstream `getActiveTools` semantics: the active set decides
/// what the model sees; names the core doesn't know match nothing —
/// they simply name no declaration).
fn filter_active_tool_defs(defs: Vec<Value>, names: &[String]) -> Vec<Value> {
    let names: std::collections::HashSet<&str> = names.iter().map(String::as_str).collect();
    defs.into_iter()
        .filter(|t| {
            t.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| names.contains(n))
        })
        .collect()
}

/// The wire tool-call form is `arguments`; the core's stored form
/// (what the provider + the next turn's `convert_to_llm` see) is
/// `input` — normalize a handler-returned conversation back (the
/// filtered messages re-serialized the wire shape). A block carrying
/// BOTH keys is left untouched (the stored key wins).
fn normalize_stored_tool_calls(convo: &mut [Value]) {
    for m in convo.iter_mut() {
        if m.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = m.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for b in blocks.iter_mut() {
            if b.get("type").and_then(Value::as_str) == Some("toolCall")
                && b.get("arguments").is_some()
                && b.get("input").is_none()
            {
                if let Some(obj) = b.as_object_mut() {
                    let args = obj.remove("arguments").unwrap();
                    obj.insert("input".into(), args);
                }
            }
        }
    }
}

/// The merged tool definitions' names (the `set_active_tools` host
/// target's universe read: built-ins + MCP `direct` + the extensions'
/// model-visible tools, filtered by the active-set override when one is
/// in flight).
pub(crate) fn merged_tool_names(ctx: &Core) -> Vec<String> {
    merged_tool_defs(ctx)
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// WP-1216 bug fix 2: a NEW SESSION starts with the built-in tool set —
/// the previous session's core-ext `set_active_tools` override (e.g. a
/// plan-mode filter, or a set left in flight by a faulted extension)
/// does not leak into it. The cli calls this at every session start
/// (the startup `session_start` fan-out point and the in-process TUI
/// resume) BEFORE the extensions run their `session_start` handlers, so
/// a core-ext's resume-restore runs on a clean slate.
pub(crate) fn reset_active_tools(ctx: &Core) {
    *ctx.active_tools.lock().unwrap() = None;
}
/// Upstream agent-session.ts before_agent_start ingestion: the handler
/// result is `Pick<CustomMessage, "customType" | "content" | "display" |
/// "details">` (no role); tag it `role: "custom"`, normalize
/// missing/null content to `[]` (untyped extensions), keep the detail
/// fields, stamp a timestamp.
fn normalize_custom_message(m: &Value) -> Value {
    let content = match m.get("content") {
        Some(c) if !c.is_null() => c.clone(),
        _ => Value::Array(Vec::new()),
    };
    let mut v = serde_json::Map::new();
    v.insert("role".into(), json!("custom"));
    if let Some(ct) = m.get("customType") {
        v.insert("customType".into(), ct.clone());
    }
    v.insert("content".into(), content);
    if let Some(d) = m.get("display") {
        v.insert("display".into(), d.clone());
    }
    if let Some(d) = m.get("details") {
        v.insert("details".into(), d.clone());
    }
    v.insert("timestamp".into(), json!(crate::session::now_ms()));
    Value::Object(v)
}

/// Upstream COMPACTION_SUMMARY_PREFIX/SUFFIX (core/messages.ts).
const COMPACTION_SUMMARY_PREFIX: &str = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";
const COMPACTION_SUMMARY_SUFFIX: &str = "\n</summary>";

/// Upstream convertToLlm (core/messages.ts): make the conversation
/// LLM-safe for the provider. The four standard roles pass through;
/// `custom` and `compactionSummary` become user messages (string content
/// as a text block); anything else is filtered. Without this, raw
/// extension messages (no role, string content) reach the streamer and
/// crash strict extension providers, and the built-in drivers silently
/// dropped custom entries and compaction summaries (v0 shortcut).
fn convert_to_llm(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .filter_map(|m| {
            let role = m.get("role").and_then(Value::as_str)?;
            match role {
                "system" | "user" | "assistant" | "toolResult" => Some(m.clone()),
                "custom" => {
                    let content = match m.get("content") {
                        Some(Value::String(s)) => json!([{
                            "type": "text",
                            "text": s
                        }]),
                        Some(Value::Array(_)) => m.get("content").cloned().unwrap(),
                        _ => return None,
                    };
                    Some(json!({
                        "role": "user",
                        "content": content,
                        "timestamp": m.get("timestamp").cloned().unwrap_or(Value::Null)
                    }))
                }
                "compactionSummary" => {
                    let summary = m
                        .get("content")
                        .and_then(Value::as_array)
                        .and_then(|b| b.first())
                        .and_then(|b| b.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Some(json!({
                        "role": "user",
                        "content": [{
                            "type": "text",
                            "text": COMPACTION_SUMMARY_PREFIX.to_string() + summary + COMPACTION_SUMMARY_SUFFIX
                        }],
                        "timestamp": m.get("timestamp").cloned().unwrap_or(Value::Null)
                    }))
                }
                // UI-only/unknown roles are filtered (upstream default arm).
                _ => None,
            }
        })
        .collect()
}

/// WP-1214: apply a `before_agent_start` section set/delete patch to the
/// run's system prompt. A non-empty string renders the section (the
/// upstream `buildSystemPromptSections` custom-section wrap:
/// `<name>\ncontent\n</name>` — the parts are joined with a blank line,
/// custom sections last, after the base prompt's sections); an EMPTY
/// string is dropped (upstream admits only truthy content: `if (content)
/// promptSections[name] = content`, and `getSystemMessageText` filters
/// empty parts — no tag, not even a blank one); `null` deletes (the
/// core's base prompt carries no custom sections, so a delete renders
/// nothing). The sections render in map order (the serde_json map order —
/// alphabetical for the core's single-section case).
fn apply_prompt_sections(base: &str, sections: &serde_json::Map<String, Value>) -> String {
    let mut out = base.to_string();
    for (name, content) in sections {
        if let Some(c) = content.as_str().filter(|c| !c.is_empty()) {
            out.push_str(&format!("\n\n<{name}>\n{c}\n</{name}>"));
        }
    }
    out
}

fn build_conversation(ctx: &Core, system_prompt: &str, custom: &[Value]) -> Vec<Value> {
    let tool_defs = merged_tool_defs(ctx);
    let mut v = vec![
        json!({"role":"system","content":system_prompt,"toolsAdded":tool_defs,"timestamp":now_ms()}),
    ];
    v.extend(custom.iter().cloned());
    v.extend(ctx.session.transcript().iter().cloned());
    // WP-1009 (upstream 4be4cb4): per-request image swap — a model without
    // image input never sees an image block; the session keeps it for a
    // later vision model.
    swap_images_for_model(
        &mut v,
        model_supports_image_value(&active_model(ctx), ctx.registry()),
    );
    v
}

/// WP-1009 (upstream 4be4cb4): replace image blocks with a placeholder in
/// user messages when the model has no image input (the exact upstream
/// user-message text). Non-image blocks and other roles are untouched.
fn swap_images_for_model(messages: &mut [Value], supports_image: bool) {
    if supports_image {
        return;
    }
    for msg in messages.iter_mut() {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
            continue;
        };
        let has_image = blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("image"));
        if !has_image {
            continue;
        }
        let swapped: Vec<Value> = blocks
            .iter()
            .map(|b| {
                if b.get("type").and_then(Value::as_str) == Some("image") {
                    json!({"type":"text","text":"(image omitted: model does not support images)"})
                } else {
                    b.clone()
                }
            })
            .collect();
        msg["content"] = json!(swapped);
    }
}

/// The active model object (cloned; never holds the lock across callers).
fn active_model(ctx: &Core) -> Value {
    ctx.model.lock().unwrap().0.clone()
}

/// WP-1009: does the active model accept image input? The model object's own
/// `input` array wins (extension catalogs), the bundled registry is the
/// fallback; an unknown model keeps the v0 behavior (send the image).
fn model_supports_image_value(active: &Value, registry: &crate::registry::ModelRegistry) -> bool {
    if let Some(input) = active.get("input").and_then(Value::as_array) {
        return input.iter().any(|m| m.as_str() == Some("image"));
    }
    let provider = active.get("provider").and_then(Value::as_str).unwrap_or("");
    let id = active.get("id").and_then(Value::as_str).unwrap_or("");
    match registry.resolve(provider, id) {
        Some(m) => m.input.iter().any(|i| i == "image"),
        None => true,
    }
}

/// WP-1009 (upstream 4be4cb4): a `read` image result under a non-vision
/// model gets `details.imageUnsupportedByModel` plus the TUI-only warning
/// line (the model context stays clean — upstream keeps the diagnostic out
/// of what the model gets). Returns the warning for TUI display.
fn read_image_warning(
    name: &str,
    details: &mut Value,
    supports_image: bool,
    model_id: &str,
) -> Option<String> {
    if name != "read"
        || details.get("type").and_then(Value::as_str) != Some("image")
        || supports_image
    {
        return None;
    }
    details["imageUnsupportedByModel"] = json!(model_id);
    Some(format!(
        "[{model_id} does not support images; it saw a placeholder instead]"
    ))
}

/// E5S20: the status bar's context usage (upstream `getContextUsage`
/// semantics, pinned): the compaction-aware message projection
/// (`project_messages`) + the `estimateContextTokens` anchor (last valid
/// assistant usage + the chars/4 tail). Returns (tokens, window) — window
/// is `None` when the model is not cataloged (fake → the TUI shows zeros).
/// Divergence: upstream reports `percent: null` until an assistant
/// responds after a compaction; pi-rust's estimate is always a number
/// (the chars/4 fallback covers that window).
fn context_usage(ctx: &Core) -> (u64, Option<u64>) {
    let active = ctx.model.lock().unwrap().0.clone();
    let p = active
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("fake")
        .to_string();
    let m = active
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("fake")
        .to_string();
    let window = ctx
        .registry()
        .resolve(&p, &m)
        .and_then(|x| x.context_window)
        .unwrap_or(0);
    let msgs = crate::session::project_messages(&ctx.session.entries());
    (
        crate::session::estimate_context_tokens(&msgs),
        (window > 0).then_some(window),
    )
}

fn assistant_message(turn: &AssistantTurn, model: &Value) -> Value {
    let mut content = Vec::new();
    // E5S2: the thinking block leads (upstream order: thinking, then text,
    // then tool calls); `thinkingSignature` carries the replay data.
    if let Some(t) = &turn.thinking {
        let mut block = json!({"type":"thinking","thinking":t});
        if let Some(sig) = &turn.thinking_signature {
            block["thinkingSignature"] = json!(sig);
        }
        content.push(block);
    }
    if let Some(t) = &turn.text {
        content.push(json!({"type":"text","text":t}));
    }
    for tc in &turn.tool_calls {
        // pi-ai shape: toolCall blocks carry `input` (upstream session files).
        content.push(json!({"type":"toolCall","id":tc.id,"name":tc.name,"input":tc.input}));
    }
    let (provider, mid) = (
        model.get("provider").cloned().unwrap_or(json!("fake")),
        model.get("id").cloned().unwrap_or(json!("fake")),
    );
    json!({"role":"assistant","content":content,"api":"fake","provider":provider,"model":mid,
        "usage":{"input":turn.usage.input,"output":turn.usage.output,
                 "cacheRead":turn.usage.cache_read,"cacheWrite":turn.usage.cache_write},
        "stopReason":if turn.tool_calls.is_empty(){"stop"}else{"toolUse"},"timestamp":crate::session::now_iso()})
}

/// WP-701: `ready`/`providers_changed` `providers` payload -> extension model
/// map keyed `provider/id` (per-turn routing + set_model validation key).
pub(crate) fn parse_providers(payload: &Value) -> std::collections::BTreeMap<String, Value> {
    let mut map = std::collections::BTreeMap::new();
    let Some(providers) = payload.get("providers").and_then(Value::as_array) else {
        return map;
    };
    for entry in providers {
        // Legacy name-only entries are not routable.
        let (Some(name), Some(models)) = (
            entry.get("name").and_then(Value::as_str),
            entry.get("models").and_then(Value::as_array),
        ) else {
            continue;
        };
        for m in models {
            let Some(id) = m.get("id").and_then(Value::as_str) else {
                continue;
            };
            let provider = m.get("provider").and_then(Value::as_str).unwrap_or(name);
            let mut model = m.clone();
            model["provider"] = Value::String(provider.to_string());
            map.insert(format!("{provider}/{id}"), model);
        }
    }
    map
}

/// WP-701: token usage from an upstream `done` message (camelCase wire).
fn usage_from_message(v: Option<&Value>) -> crate::model::Usage {
    let Some(u) = v else {
        return crate::model::Usage::default();
    };
    crate::model::Usage {
        input: u.get("input").and_then(Value::as_u64).unwrap_or(0),
        output: u.get("output").and_then(Value::as_u64).unwrap_or(0),
        cache_read: u.get("cacheRead").and_then(Value::as_u64).unwrap_or(0),
        cache_write: u.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0),
    }
}

/// WP-701: maps a run of upstream `AssistantMessageEvent`s (forwarded by the
/// sidecar as `provider_stream_event` lines) to an AssistantTurn. `done` is
/// authoritative for text/tool calls/usage; accumulated `text_delta` /
/// `toolcall_end` state is the fallback when the done message carries no
/// content. `error` is terminal; a run without a terminal event is an error.
pub(crate) fn provider_events_to_turn(events: &[Value]) -> Result<AssistantTurn, String> {
    use crate::model::ToolCallSpec;
    let mut text = String::new();
    let mut thinking = String::new(); // E5S2
    let mut tool_calls: Vec<ToolCallSpec> = Vec::new();
    for ev in events {
        match ev.get("type").and_then(Value::as_str) {
            Some("text_delta") => {
                if let Some(d) = ev.get("delta").and_then(Value::as_str) {
                    text.push_str(d);
                }
            }
            // E5S2: extension/plugin provider thinking stream.
            Some("thinking_delta") => {
                if let Some(d) = ev.get("delta").and_then(Value::as_str) {
                    thinking.push_str(d);
                }
            }
            Some("toolcall_end") => {
                if let Some(tc) = ev.get("toolCall") {
                    tool_calls.push(ToolCallSpec {
                        id: tc
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: tc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        input: tc.get("arguments").cloned().unwrap_or(Value::Null),
                    });
                }
            }
            Some("done") => {
                let message = ev.get("message").cloned().unwrap_or(Value::Null);
                let usage = usage_from_message(message.get("usage"));
                // The done message is authoritative when it carries content;
                // otherwise fall back to the accumulated deltas/tool calls.
                let content = message.get("content").and_then(Value::as_array);
                let has_content = content.is_some_and(|c| !c.is_empty());
                if has_content {
                    let mut final_text = String::new();
                    let mut final_thinking = String::new();
                    let mut final_thinking_sig: Option<String> = None;
                    let mut final_tools: Vec<ToolCallSpec> = Vec::new();
                    for part in content.unwrap() {
                        match part.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(t) = part.get("text").and_then(Value::as_str) {
                                    final_text.push_str(t);
                                }
                            }
                            // E5S2: extension/plugin provider thinking block.
                            Some("thinking") => {
                                if let Some(t) = part.get("thinking").and_then(Value::as_str) {
                                    final_thinking.push_str(t);
                                }
                                if let Some(s) =
                                    part.get("thinkingSignature").and_then(Value::as_str)
                                {
                                    final_thinking_sig = Some(s.to_string());
                                }
                            }
                            Some("toolCall") => final_tools.push(ToolCallSpec {
                                id: part
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                name: part
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                input: part.get("arguments").cloned().unwrap_or(Value::Null),
                            }),
                            _ => {}
                        }
                    }
                    return Ok(AssistantTurn {
                        text: Some(final_text),
                        tool_calls: final_tools,
                        usage,
                        thinking: Some(final_thinking).filter(|s| !s.is_empty()),
                        thinking_signature: final_thinking_sig,
                    });
                }
                return Ok(AssistantTurn {
                    text: Some(text),
                    tool_calls,
                    usage,
                    thinking: Some(thinking).filter(|s| !s.is_empty()),
                    thinking_signature: None,
                });
            }
            Some("error") => {
                let msg = ev
                    .pointer("/error/errorMessage")
                    .and_then(Value::as_str)
                    .unwrap_or("provider stream error");
                return Err(msg.to_string());
            }
            _ => {}
        }
    }
    Err("provider stream ended without a terminal event".into())
}

fn summarize(content: &Value) -> String {
    let s = content
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let s = s.trim().to_string();
    if s.chars().count() > 160 {
        let mut out: String = s.chars().take(160).collect();
        out.push('…');
        out
    } else {
        s
    }
}

#[cfg(test)]
mod provider_stream_tests {
    use super::{parse_providers, provider_events_to_turn, usage_from_message};
    use crate::model::Usage;
    use serde_json::{json, Value};

    fn done_event(
        content: serde_json::Value,
        usage: Option<serde_json::Value>,
    ) -> serde_json::Value {
        let mut message =
            json!({"role":"assistant","content":content,"stopReason":"stop","timestamp":1});
        if let Some(u) = usage {
            message["usage"] = u;
        }
        json!({"type":"done","reason":"stop","message":message})
    }

    #[test]
    fn maps_text_deltas_and_toolcall_end_with_done_message() {
        let events = vec![
            json!({"type":"start","partial":{"role":"assistant","content":[]}}),
            json!({"type":"text_delta","contentIndex":0,"delta":"Hello ","partial":{}}),
            json!({"type":"text_delta","contentIndex":0,"delta":"world","partial":{}}),
            json!({"type":"toolcall_end","contentIndex":1,"toolCall":{"type":"toolCall","id":"tc_1","name":"bash","arguments":{"command":"ls"}},"partial":{}}),
            done_event(
                json!([{"type":"text","text":"Hello world"},{"type":"toolCall","id":"tc_1","name":"bash","arguments":{"command":"ls"}}]),
                Some(json!({"input":7,"output":11,"cacheRead":3,"cacheWrite":4})),
            ),
        ];
        let turn = provider_events_to_turn(&events).expect("done stream maps to a turn");
        assert_eq!(turn.text.as_deref(), Some("Hello world"));
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "tc_1");
        assert_eq!(turn.tool_calls[0].name, "bash");
        assert_eq!(turn.tool_calls[0].input, json!({"command":"ls"}));
        assert_eq!(
            turn.usage,
            Usage {
                input: 7,
                output: 11,
                cache_read: 3,
                cache_write: 4
            }
        );
    }

    /// E5S2: the done message's thinking block lands on the turn (plugin /
    /// extension provider path), with the replay signature.
    #[test]
    fn e5s2_done_message_thinking_block_lands_on_turn() {
        let events = vec![
            json!({"type":"thinking_delta","contentIndex":0,"delta":"think ","partial":{}}),
            json!({"type":"thinking_delta","contentIndex":0,"delta":"more","partial":{}}),
            done_event(
                json!([
                    {"type":"thinking","thinking":"think more","thinkingSignature":"SIG"},
                    {"type":"text","text":"ans"}
                ]),
                None,
            ),
        ];
        let turn = provider_events_to_turn(&events).unwrap();
        assert_eq!(turn.text.as_deref(), Some("ans"));
        assert_eq!(turn.thinking.as_deref(), Some("think more"));
        assert_eq!(turn.thinking_signature.as_deref(), Some("SIG"));

        // No done content: the accumulated thinking_delta stream is kept.
        let events = vec![
            json!({"type":"thinking_delta","contentIndex":0,"delta":"acc","partial":{}}),
            json!({"type":"done","reason":"stop","message":{"role":"assistant","content":[]}}),
        ];
        let turn = provider_events_to_turn(&events).unwrap();
        assert_eq!(turn.thinking.as_deref(), Some("acc"));
        assert_eq!(turn.thinking_signature, None);
    }

    /// E5S2: the stored assistant message carries the thinking block (with
    /// signature) ahead of the text.
    #[test]
    fn e5s2_assistant_message_carries_thinking_block() {
        let turn = crate::model::AssistantTurn {
            text: Some("ans".into()),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            thinking: Some("thought".into()),
            thinking_signature: Some("SIG".into()),
        };
        let m = super::assistant_message(&turn, &json!({"provider":"anthropic","id":"claude"}));
        let c = m["content"].as_array().unwrap();
        assert_eq!(c[0]["type"], "thinking");
        assert_eq!(c[0]["thinking"], "thought");
        assert_eq!(c[0]["thinkingSignature"], "SIG");
        assert_eq!(c[1]["type"], "text");

        // No thinking: the stored shape is unchanged.
        let turn = crate::model::AssistantTurn {
            text: Some("ans".into()),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            thinking: None,
            thinking_signature: None,
        };
        let m = super::assistant_message(&turn, &json!({"provider":"fake","id":"fake"}));
        assert_eq!(m["content"].as_array().unwrap().len(), 1);
    }

    /// E5S5 slice 1: `/compact` (Item::Compact) runs the existing
    /// compaction path on demand — a compaction entry lands at the end of
    /// the session, and the outcome is reported as a TUI system line.
    #[tokio::test]
    async fn e5s5_compact_on_demand_compacts_and_reports() {
        let (ctxr, _dir) = super::wp1216_session_reset_tests::minimal_core();
        let ctx: &super::Core = &ctxr;
        // The settings keepRecentTokens knob (E5S21) small, so the cut
        // leaves only the newest turn in the keep window — the manual
        // path must compact the rest (fake model: no catalog window →
        // the auto gate is off; the manual path must not need it).
        let raw = std::sync::Arc::as_ptr(&ctxr) as *mut super::Core;
        unsafe {
            (*raw).compaction_settings = Some(crate::config::CompactionSettings {
                keep_recent_tokens: Some(20),
                ..Default::default()
            });
        }
        // A real conversation to summarize.
        for i in 0..6 {
            ctx.session.append_message(
                &json!({"role":"user","content":[{"type":"text","text":format!("message {i}")}]}),
            );
            ctx.session.append_message(&json!({
                "role":"assistant","content":[{"type":"text","text":format!("reply {i}")}],
                "provider":"fake","model":"fake-model"
            }));
        }
        super::compact_on_demand(ctx, Some("focus on the numbers")).await;
        let entries = ctx.session.entries();
        let last = entries.last().unwrap();
        assert_eq!(
            last.get("type").and_then(Value::as_str),
            Some("compaction"),
            "a compaction entry must land: {entries:?}"
        );
        assert_eq!(last.get("reason").and_then(Value::as_str), Some("manual"));
        // The transcript projects to summary + kept tail (the older
        // messages are summarized away; the newest ones survive).
        let projected = crate::session::project_messages(&entries);
        assert!(
            projected
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("compactionSummary")),
            "{projected:?}"
        );
        assert!(
            projected.iter().any(
                |m| m.get("content").and_then(Value::as_array).is_some_and(|c| c
                    .iter()
                    .any(|b| b.get("text").and_then(Value::as_str) == Some("reply 5")))
            ),
            "the kept tail must survive the cut: {projected:?}"
        );
        // The summarized-away head must NOT be in the projection.
        assert!(
            !projected
                .iter()
                .any(
                    |m| m.get("content").and_then(Value::as_array).is_some_and(|c| c
                        .iter()
                        .any(|b| b.get("text").and_then(Value::as_str) == Some("message 0")))
                ),
            "message 0 must be summarized away: {projected:?}"
        );
        // The TUI outcome line (success).
        assert!(
            ctx.log
                .tui_events()
                .iter()
                .any(|e| e.get("kind").and_then(Value::as_str) == Some("system")
                    && e.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.starts_with("compact: done"))),
            "{:?}",
            ctx.log.tui_events()
        );
        // A second /compact reports "already compacted" (no new entry).
        let before = ctx.session.entries().len();
        super::compact_on_demand(ctx, None).await;
        assert_eq!(ctx.session.entries().len(), before);
        assert!(
            ctx.log
                .tui_events()
                .iter()
                .any(|e| e.get("kind").and_then(Value::as_str) == Some("system")
                    && e.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.contains("already compacted"))),
            "{:?}",
            ctx.log.tui_events()
        );
    }

    /// E5S5 slice 1 (bug review): a failed manual /compact (the summary
    /// call errors — here a dead endpoint) reports "compact: failed" and
    /// never a false "compact: done", even when an older compaction entry
    /// already exists in the session.
    #[tokio::test]
    async fn e5s5_compact_failure_reports_failure_not_done() {
        let (mut ctxr, _dir) = super::wp1216_session_reset_tests::minimal_core();
        // keepRecentTokens small so there is something to summarize…
        let c = std::sync::Arc::get_mut(&mut ctxr).unwrap();
        c.compaction_settings = Some(crate::config::CompactionSettings {
            keep_recent_tokens: Some(20),
            ..Default::default()
        });
        // …a dead provider endpoint…
        c.provider = std::sync::Arc::new(std::sync::Mutex::new(Some(
            crate::provider::ProviderDriver::OpenAi(std::sync::Arc::new(
                crate::provider::openai::OpenAiDriver::new(
                    "http://127.0.0.1:1/v1".into(), // a port nothing listens on
                    "test-key".into(),
                    "test-model".into(),
                ),
            )),
        )));
        let ctx: &super::Core = &ctxr;
        // …an older compaction entry (the false-done trigger); its
        // firstKeptEntryId points at the real first entry.
        ctx.session
            .append_message(&json!({"role":"user","content":[{"type":"text","text":"old work"}]}));
        let first_id = ctx
            .session
            .entries()
            .first()
            .and_then(|e| e.get("id"))
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        ctx.session.append_compaction(
            "threshold",
            "old summary",
            &first_id,
            100,
            None,
            false,
            None,
        );
        // …fresh context after it, long enough that the keep window
        // (20 tokens) leaves something to summarize (the old summary's
        // firstKeptEntryId points at the real first entry).
        for i in 0..10 {
            ctx.session.append_message(&json!({"role":"user","content":[{"type":"text","text":format!("new work item {i} with some length")}]}));
            ctx.session.append_message(&json!({
                "role":"assistant","content":[{"type":"text","text":format!("reply {i} with some length")}],
                "provider":"fake","model":"fake-model"
            }));
        }
        super::compact_on_demand(ctx, None).await;
        let entries = ctx.session.entries();
        // Still exactly ONE compaction entry (the old one) — the failed
        // attempt appended nothing.
        let compactions: Vec<_> = entries
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("compaction"))
            .collect();
        assert_eq!(compactions.len(), 1, "no new entry on failure: {entries:?}");
        assert_eq!(
            compactions[0].get("summary").and_then(Value::as_str),
            Some("old summary")
        );
        // The transcript says failed, and never "done".
        let events = ctx.log.tui_events();
        assert!(
            events
                .iter()
                .any(|e| e.get("kind").and_then(Value::as_str) == Some("system")
                    && e.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.starts_with("compact: failed"))),
            "{:?}",
            events
        );
        assert!(
            !events.iter().any(|e| e
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| t.starts_with("compact: done"))),
            "no false done line: {events:?}"
        );
    }

    /// E5S5 slice 1 (bug review round 2): the outcome rule is range-based —
    /// a compaction entry that is NOT the last entry (an in-process core-ext
    /// session_compact handler appends its own entry inline in the fan_out)
    /// still counts as appended, so a success never reports "failed".
    #[tokio::test]
    async fn e5s5_compact_outcome_range_based_with_trailing_ext_entry() {
        let (ctxr, _dir) = super::wp1216_session_reset_tests::minimal_core();
        let ctx: &super::Core = &ctxr;
        for i in 0..6 {
            ctx.session
                .append_message(&json!({"role":"user","content":[{"type":"text","text":format!("message {i} with length")}]}));
            ctx.session.append_message(&json!({
                "role":"assistant","content":[{"type":"text","text":format!("reply {i} with length")}],
                "provider":"fake","model":"fake-model"
            }));
        }
        let before = ctx.session.entries().len();
        // Simulate the fan_out ordering: the compaction entry lands, then an
        // inline core-ext handler appends its own entry after it.
        ctx.session
            .append_compaction("manual", "s", "e1", 100, None, false, None);
        ctx.session
            .append_custom_message("wp704-compacted", vec![json!({"summary":"s"})], true);
        let entries_after = ctx.session.entries();
        // The rule compact_on_demand uses (range-based, not last-based).
        let appended = entries_after.len() > before
            && entries_after[before..]
                .iter()
                .any(|e| e.get("type").and_then(Value::as_str) == Some("compaction"));
        assert!(
            appended,
            "the compaction entry must be found in the appended range even with a trailing ext entry: {entries_after:?}"
        );
        assert_ne!(
            entries_after
                .last()
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str),
            Some("compaction"),
            "the test is only meaningful if last() is NOT the compaction entry"
        );
    }

    /// E5S5 slice 1: a session smaller than the keep window is refused with
    /// the "nothing to compact" system line (no entry, no state change).
    #[tokio::test]
    async fn e5s5_compact_too_small_is_refused() {
        let (ctxr, _dir) = super::wp1216_session_reset_tests::minimal_core();
        let ctx: &super::Core = &ctxr;
        // A short conversation: below the default keep window (20000
        // tokens) — the manual path must refuse, not compact.
        ctx.session
            .append_message(&json!({"role":"user","content":[{"type":"text","text":"hi"}]}));
        ctx.session.append_message(&json!({
            "role":"assistant","content":[{"type":"text","text":"hello"}],
            "provider":"fake","model":"fake-model"
        }));
        super::compact_on_demand(ctx, None).await;
        let entries = ctx.session.entries();
        assert!(
            !entries
                .iter()
                .any(|e| e.get("type").and_then(Value::as_str) == Some("compaction")),
            "no compaction entry for a too-small session: {entries:?}"
        );
        assert!(
            ctx.log
                .tui_events()
                .iter()
                .any(|e| e.get("kind").and_then(Value::as_str) == Some("system")
                    && e.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.contains("nothing to compact"))),
            "{:?}",
            ctx.log.tui_events()
        );
    }

    /// E5S21: the settings `compaction` knobs override the upstream
    /// defaults; an explicit `enabled: false` disables auto-compaction.
    #[tokio::test]
    async fn e5s21_compaction_settings_knobs() {
        let (ctx, _dir) = super::wp1216_session_reset_tests::minimal_core();
        ctx.model.lock().unwrap().0 = json!({"provider":"openai","id":"gpt-5"});
        apply_knobs(&ctx, crate::config::CompactionSettings::default(), None);
        // Defaults (no settings): the upstream constants.
        assert_eq!(
            super::compaction_settings(&ctx),
            Some((400_000, 16_384, 20_000))
        );
        // Settings knobs override.
        apply_knobs(
            &ctx,
            crate::config::CompactionSettings {
                enabled: None,
                reserve_tokens: Some(111),
                keep_recent_tokens: Some(222),
            },
            None,
        );
        assert_eq!(super::compaction_settings(&ctx), Some((400_000, 111, 222)));
        // Explicit disabled wins over everything.
        apply_knobs(
            &ctx,
            crate::config::CompactionSettings {
                enabled: Some(false),
                ..Default::default()
            },
            None,
        );
        assert_eq!(super::compaction_settings(&ctx), None);
        // The scenario override still wins over the settings.
        apply_knobs(&ctx, Default::default(), Some((1, 2, 3)));
        assert_eq!(super::compaction_settings(&ctx), Some((1, 2, 3)));
    }

    /// E5S21 test helper: the Core fields are settable only before the
    /// test's Arc is shared — `minimal_core` returns the pre-Arc value, so
    /// the direct assignments below are the honest path.
    fn apply_knobs(
        ctx: &std::sync::Arc<super::Core>,
        settings: crate::config::CompactionSettings,
        override_: Option<(u64, u64, u64)>,
    ) {
        // The fields are plain data; set them via the Arc (the Arc is not
        // shared in this test).
        let raw = std::sync::Arc::as_ptr(ctx) as *mut super::Core;
        unsafe {
            if override_.is_some() {
                (*raw).compact_override = override_;
            }
            (*raw).compaction_settings = Some(settings);
        }
    }

    /// E5S21: context usage — the compaction-aware projection + the
    /// last-usage anchor; uncataloged model → no window (fake shows zeros).
    #[tokio::test]
    async fn e5s20_context_usage_anchors_on_last_assistant_usage() {
        let (ctx, dir) = super::wp1216_session_reset_tests::minimal_core();
        let _ = dir;
        // A conversation whose text is small but whose assistant usage is
        // large: the estimate must anchor on the usage, not the chars/4.
        ctx.session
            .append_message(&json!({"role":"user","content":[{"type":"text","text":"hi"}]}));
        ctx.session.append_message(&json!({
            "role":"assistant","content":[{"type":"text","text":"ok"}],
            "provider":"fake","model":"fake-model",
            "usage":{"input":100000,"output":50,"cacheRead":0,"cacheWrite":0,"totalTokens":100050}
        }));
        ctx.session
            .append_message(&json!({"role":"user","content":[{"type":"text","text":"more"}]}));
        // Fake model: no window; tokens = 100050 (usage) + "more" (chars/4 = 1).
        let (tokens, window) = super::context_usage(&ctx);
        assert!(window.is_none(), "{window:?}");
        assert!((100050..=100052).contains(&tokens), "{tokens}");

        // A cataloged model resolves its window.
        ctx.model.lock().unwrap().0 = json!({"provider":"openai","id":"gpt-5"});
        let (tokens, window) = super::context_usage(&ctx);
        assert_eq!(window, Some(400_000), "{window:?}");
        assert!((100050..=100052).contains(&tokens), "{tokens}");
    }
    #[test]
    fn terminal_error_event_yields_the_error_message() {
        let events = vec![
            json!({"type":"start","partial":{}}),
            json!({"type":"error","reason":"error","error":{"role":"assistant","stopReason":"error","errorMessage":"boom from fake provider"}}),
        ];
        let err = provider_events_to_turn(&events).unwrap_err();
        assert_eq!(err, "boom from fake provider");
    }

    #[test]
    fn stream_without_terminal_event_is_an_error() {
        let events = vec![
            json!({"type":"start","partial":{}}),
            json!({"type":"text_delta","contentIndex":0,"delta":"x","partial":{}}),
        ];
        let err = provider_events_to_turn(&events).unwrap_err();
        assert!(err.contains("terminal"), "{err}");
    }

    #[test]
    fn done_without_message_falls_back_to_accumulated_state() {
        let events = vec![
            json!({"type":"text_delta","contentIndex":0,"delta":"acc ","partial":{}}),
            json!({"type":"text_delta","contentIndex":0,"delta":"text","partial":{}}),
            json!({"type":"toolcall_end","contentIndex":1,"toolCall":{"type":"toolCall","id":"tc_9","name":"read","arguments":{"path":"f"}},"partial":{}}),
            json!({"type":"done","reason":"stop","message":{"role":"assistant","content":[]}}),
        ];
        let turn = provider_events_to_turn(&events).expect("fallback turn");
        assert_eq!(turn.text.as_deref(), Some("acc text"));
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "read");
        assert_eq!(turn.usage, Usage::default());
    }

    #[test]
    fn parse_providers_builds_provider_id_keys() {
        let payload = json!({"providers":[
            {"name":"faketest","models":[
                {"provider":"faketest","id":"faketest/echo-1","api":"faketest-api","name":"Fake Echo 1"}
            ]},
            {"name":"other","models":[
                {"id":"other/m-1"}
            ]}
        ]});
        let map = parse_providers(&payload);
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("faketest/faketest/echo-1")
                .expect("first model")
                .get("api"),
            Some(&json!("faketest-api"))
        );
        // A model entry without `provider` inherits the registered name.
        let m = map.get("other/other/m-1").expect("second model");
        assert_eq!(m.get("provider"), Some(&json!("other")));
        // Legacy name-only entries are not routable.
        let map = parse_providers(&json!({"providers":["legacy-name"]}));
        assert!(map.is_empty());
    }

    #[test]
    fn usage_from_message_maps_camel_case_fields() {
        let u = usage_from_message(Some(
            &json!({"input":1,"output":2,"cacheRead":3,"cacheWrite":4,"totalTokens":10}),
        ));
        assert_eq!(
            u,
            Usage {
                input: 1,
                output: 2,
                cache_read: 3,
                cache_write: 4
            }
        );
        assert_eq!(usage_from_message(None), Usage::default());
    }
}

#[cfg(test)]
mod wp1009_image_tests {
    use super::{model_supports_image_value, read_image_warning, swap_images_for_model};
    use serde_json::{json, Value};

    fn user_msg_with_image() -> Value {
        json!({"role":"user","content":[
            {"type":"text","text":"look"},
            {"type":"image","mimeType":"image/png","data":"aW1n"}
        ]})
    }

    #[test]
    fn swap_replaces_images_only_for_non_vision_models() {
        let mut vision = vec![user_msg_with_image()];
        swap_images_for_model(&mut vision, true);
        assert!(
            vision[0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["type"] == "image"),
            "vision model keeps the image block"
        );

        let mut text_only = vec![user_msg_with_image()];
        swap_images_for_model(&mut text_only, false);
        let blocks = text_only[0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0], json!({"type":"text","text":"look"}));
        assert_eq!(
            blocks[1],
            json!({"type":"text","text":"(image omitted: model does not support images)"})
        );

        // Non-user roles are untouched.
        let mut assistant = vec![json!({"role":"assistant","content":[
            {"type":"image","mimeType":"image/png","data":"x"}
        ]})];
        swap_images_for_model(&mut assistant, false);
        assert_eq!(assistant[0]["content"][0]["type"], "image");
    }

    #[test]
    fn read_image_warning_names_the_model_and_sets_details() {
        let mut details = json!({"type":"image","data":"aW1n","mimeType":"image/png"});
        let w = read_image_warning("read", &mut details, false, "text-model-1");
        assert_eq!(
            w.as_deref(),
            Some("[text-model-1 does not support images; it saw a placeholder instead]")
        );
        assert_eq!(details["imageUnsupportedByModel"], "text-model-1");

        let mut vision = json!({"type":"image","data":"aW1n","mimeType":"image/png"});
        assert_eq!(read_image_warning("read", &mut vision, true, "m"), None);
        assert!(vision.get("imageUnsupportedByModel").is_none());

        let mut bash = json!({"exit_code":0});
        assert_eq!(read_image_warning("bash", &mut bash, false, "m"), None);
    }

    #[test]
    fn model_capability_from_input_array_then_bundled_registry() {
        let reg = crate::registry::ModelRegistry::bundled();
        assert!(model_supports_image_value(
            &json!({"id":"x","input":["text","image"]}),
            reg
        ));
        assert!(!model_supports_image_value(
            &json!({"id":"x","input":["text"]}),
            reg
        ));
        // Fallback: bundled catalog (bedrock vision vs text-only).
        assert!(model_supports_image_value(
            &json!({"provider":"amazon-bedrock","id":"amazon.nova-2-lite-v1:0"}),
            reg
        ));
        assert!(!model_supports_image_value(
            &json!({"provider":"amazon-bedrock","id":"amazon.nova-micro-v1:0"}),
            reg
        ));
        // Unknown model: v0 behavior (send the image).
        assert!(model_supports_image_value(
            &json!({"provider":"nope","id":"nothing"}),
            reg
        ));
    }
}

#[cfg(test)]
mod convert_to_llm_tests {
    use super::{convert_to_llm, normalize_custom_message};
    use serde_json::json;

    #[test]
    fn ingestion_re_tags_role_less_handler_result() {
        // The shape deja-recall (and the upstream type) actually send.
        let raw = json!({"customType":"deja-recall","content":"recall text","display":false,"details":{"digest":true}});
        let m = normalize_custom_message(&raw);
        assert_eq!(m["role"], "custom");
        assert_eq!(m["customType"], "deja-recall");
        assert_eq!(m["content"], "recall text");
        assert_eq!(m["display"], false);
        assert_eq!(m["details"], json!({"digest":true}));
        assert!(m["timestamp"].is_u64());

        // Untyped extensions: missing/null content normalizes to [].
        assert_eq!(
            normalize_custom_message(&json!({"customType":"x"}))["content"],
            json!([])
        );
        assert_eq!(
            normalize_custom_message(&json!({"customType":"x","content":null}))["content"],
            json!([])
        );
    }

    #[test]
    fn standard_roles_pass_through_unchanged() {
        let in_msgs = vec![
            json!({"role":"system","content":"s","toolsAdded":[],"timestamp":1}),
            json!({"role":"user","content":[{"type":"text","text":"hi"}],"timestamp":2}),
            json!({"role":"assistant","content":[{"type":"text","text":"yo"}],"timestamp":3}),
            json!({"role":"toolResult","content":[],"toolName":"bash","timestamp":4}),
        ];
        assert_eq!(convert_to_llm(&in_msgs), in_msgs);
    }

    #[test]
    fn custom_entries_become_user_messages() {
        let out = convert_to_llm(&[
            // String content (deja-recall style) -> one text block.
            normalize_custom_message(
                &json!({"customType":"deja-recall","content":"remember 42","display":false}),
            ),
            // Array content passes through as-is.
            json!({"role":"custom","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}],"timestamp":9}),
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["role"], "user");
        assert_eq!(
            out[0]["content"],
            json!([{"type":"text","text":"remember 42"}])
        );
        assert!(out[0]["timestamp"].is_u64());
        assert_eq!(out[1]["role"], "user");
        assert_eq!(
            out[1]["content"],
            json!([{"type":"text","text":"a"},{"type":"text","text":"b"}])
        );
    }

    #[test]
    fn compaction_summary_becomes_prefixed_user_message() {
        let out = convert_to_llm(&[
            json!({"role":"compactionSummary","content":[{"type":"text","text":"the summary"}],"timestamp":5}),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["role"], "user");
        let text = out[0]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("The conversation history before this point was compacted into the following summary:\n\n<summary>\n"));
        assert!(text.ends_with("\n</summary>"));
        assert!(text.contains("the summary"));
    }

    #[test]
    fn unknown_roles_and_bad_custom_content_are_filtered() {
        let out = convert_to_llm(&[
            json!({"role":"notification","content":"ui only"}),
            json!({"content":"no role at all"}),
            json!({"role":"custom","content":123}),
        ]);
        assert!(out.is_empty(), "filtered: {out:?}");
    }
}

#[cfg(test)]
mod wp1214_sections_tests {
    use super::apply_prompt_sections;
    use serde_json::{json, Map, Value};

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().cloned().expect("object")
    }

    /// The set renders the upstream custom-section wrap, appended after
    /// the base (blank-line join, custom sections last).
    #[test]
    fn set_renders_the_upstream_wrap() {
        let out = apply_prompt_sections(
            "BASE",
            &map(
                json!({"tool_guidance": "- Use `read` for file contents; it supports text and images."}),
            ),
        );
        assert_eq!(
            out,
            "BASE\n\n<tool_guidance>\n- Use `read` for file contents; it supports text and images.\n</tool_guidance>"
        );
    }

    /// Multiple sections: one blank-line-joined wrap each, in map order.
    #[test]
    fn multiple_sections_join_with_blank_lines() {
        let out = apply_prompt_sections("BASE", &map(json!({"b": "two", "a": "one"})));
        assert_eq!(out, "BASE\n\n<a>\none\n</a>\n\n<b>\ntwo\n</b>");
    }

    /// The delete (null) renders nothing; a mixed set+delete renders the
    /// set section only.
    #[test]
    fn delete_renders_nothing() {
        assert_eq!(
            apply_prompt_sections("BASE", &map(json!({"tool_guidance": null}))),
            "BASE"
        );
        let out = apply_prompt_sections("BASE", &map(json!({"keep": "yes", "drop": null})));
        assert_eq!(out, "BASE\n\n<keep>\nyes\n</keep>");
    }

    /// An empty-string SET is dropped (upstream admits only truthy
    /// content): no tag, not even a blank one; a null still deletes, a
    /// non-empty still renders (mixed map, byte-exact).
    #[test]
    fn empty_string_set_is_dropped() {
        assert_eq!(
            apply_prompt_sections("BASE", &map(json!({"tool_guidance": ""}))),
            "BASE"
        );
        let out = apply_prompt_sections(
            "BASE",
            &map(json!({"empty": "", "drop": null, "keep": "yes"})),
        );
        assert_eq!(out, "BASE\n\n<keep>\nyes\n</keep>");
    }
}

#[cfg(test)]
mod wp1216_tool_call_tests {
    use super::{filter_active_tool_defs, normalize_stored_tool_calls};
    use serde_json::{json, Value};

    /// The `set_active_tools` last hop: the model's tool declarations
    /// are filtered by the active set (only the active tools'
    /// declarations survive; order kept; unknown names match nothing).
    #[test]
    fn active_tools_filter_keeps_only_the_set() {
        let defs = vec![
            json!({"name": "read"}),
            json!({"name": "bash"}),
            json!({"name": "edit"}),
            json!({"name": "questionnaire"}),
        ];
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // An empty set (the extension set NO tools) matches nothing —
        // the no-override case is the caller's `None`, which never
        // reaches the filter.
        assert!(filter_active_tool_defs(defs.clone(), &[]).is_empty());
        // The plan-mode set: only the declared actives survive.
        assert_eq!(
            filter_active_tool_defs(
                defs.clone(),
                &names(&["bash", "read", "grep", "find", "ls", "questionnaire"])
            ),
            vec![
                json!({"name": "read"}),
                json!({"name": "bash"}),
                json!({"name": "questionnaire"})
            ]
        );
        // Names the core doesn't know match nothing (empty set).
        assert!(filter_active_tool_defs(defs.clone(), &names(&["nonexistent"])).is_empty());
    }

    /// A filtered `context_with_system` result re-serialized the wire
    /// tool-call form (`arguments`) — it is normalized back to the
    /// stored form (`input`) before the provider call.
    #[test]
    fn context_result_tool_calls_normalize_back_to_stored_form() {
        let mut convo: Vec<Value> = vec![
            json!({"role": "assistant", "content": [
                {"type": "text", "text": "calling"},
                {"type": "toolCall", "id": "t1", "name": "bash", "arguments": {"command": "ls"}},
            ]}),
            json!({"role": "user", "content": [
                {"type": "toolCall", "id": "t2", "name": "bash", "arguments": {"x": 1}},
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "toolCall", "id": "t3", "name": "bash", "input": {"x": 2}},
            ]}),
        ];
        normalize_stored_tool_calls(&mut convo);
        // The wire-form assistant toolCall is renamed to the stored key.
        assert_eq!(
            convo[0]["content"][1],
            json!({"type": "toolCall", "id": "t1", "name": "bash", "input": {"command": "ls"}})
        );
        assert_eq!(
            convo[0]["content"][0],
            json!({"type": "text", "text": "calling"})
        );
        // Non-assistant messages are untouched (the gate).
        assert_eq!(convo[1]["content"][0]["arguments"], json!({"x": 1}));
        assert!(convo[1]["content"][0].get("input").is_none());
        // Already-stored blocks are untouched.
        assert_eq!(convo[2]["content"][0]["input"], json!({"x": 2}));
        assert!(convo[2]["content"][0].get("arguments").is_none());
    }
}

#[cfg(test)]
pub(crate) mod wp1216_session_reset_tests {
    use super::*;
    use pi_ext::host::CoreHost;

    /// A minimal `Core` for unit-driving the active-set mechanism: dead
    /// sidecar (no peers), a fresh session, no MCP servers — the model's
    /// tool universe is the built-in schemas alone. Returns the core +
    /// its scratch dir (the test cleans it up).
    pub(crate) fn minimal_core() -> (Arc<Core>, std::path::PathBuf) {
        let (dead, ev) = crate::client::BridgeClient::dead();
        let (rt, _events, _ready) = crate::bridge::BridgeRuntime::new(
            crate::coreext::placeholder_registry(),
            Arc::new(dead),
            ev,
            "sidecar".into(),
            Vec::new(),
        );
        let dir = std::env::temp_dir().join(format!(
            "pi-rust-core-reset-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (msg_tx, _msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = tokio::sync::mpsc::unbounded_channel();
        let (tools_sync_tx, _tools_sync_rx) = tokio::sync::mpsc::unbounded_channel();
        let (mcp, _) = crate::mcp::McpHost::new(None, &dir);
        let ctx = Arc::new(Core {
            rt: Arc::new(rt),
            out_mode: OutputMode::Ndjson,
            text_final: Arc::default(),
            json_tx: None,
            session: Arc::new(Session::create(dir.join("s.jsonl"), "/w").unwrap()),
            models_json: Arc::default(),
            plugins: Arc::default(),
            registry_slot: Arc::default(),
            skills: Arc::new(Vec::new()),
            log: {
                let mut l = EventLog::start(false);
                l.tui_capture = Some(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
                l
            },
            fail: Arc::default(),
            model: Arc::new(Mutex::new((
                json!({"provider":"fake","id":"fake-model"}),
                None,
            ))),
            msg_tx,
            done: Mutex::new(None),
            provider: Arc::new(Mutex::new(None)),
            agent_dir: Arc::new(std::path::PathBuf::from("/")),
            usage_total: Arc::default(),
            run_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cost_total: Arc::default(),
            tui: false,
            project_trusted: true,
            mcp: Arc::new(mcp),
            ui_tx,
            tools_sync_tx,
            compact_override: None,
            compaction_settings: None,
            wire_policy: (crate::provider::RetryPolicy::default(), true),
            shell_path: None,
            codemode_settings: None,
            active_tools: Mutex::new(None),
            system_prompt_override: None,
            append_system_prompt: Vec::new(),
            no_context_files: false,
            // The default startup selection (no settings/flags): the
            // upstream four built-ins, MCP + extension tools allowed.
            tool_selection: Arc::new(tools::compute_tool_selection(
                None, None, None, false, false,
            )),
            self_weak: std::sync::OnceLock::new(),
            queue_modes: Arc::new(Mutex::new((
                "one-at-a-time".to_string(),
                "one-at-a-time".to_string(),
            ))),
            auto_compaction: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            is_compacting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            custom_tools: std::sync::Mutex::new(Vec::new()),
        });
        // NOTE: the self-reference is NOT set here (a `Weak` would break
        // `Arc::get_mut` on the test core — the compact tests rely on it).
        // Production sets it in cli.rs; a codemode-deadline unit test sets
        // it itself (see `nested_call_settles_with_a_timeout_at_the_deadline`).
        (ctx, dir)
    }

    /// WP-1216 bug fix 2 (pins a + b): session 1's core-ext
    /// `set_active_tools` override (the plan-mode pattern) must NOT leak
    /// into session 2 — the session-start reset restores the DEFAULT
    /// built-in set. The reset is the CORE's (it runs at every session
    /// start, before the extensions' `session_start` handlers), so it
    /// holds even when the extension FAULTS while its filtered set is in
    /// flight (trigger b: no restore call ever comes).
    #[tokio::test]
    async fn session_start_reset_clears_the_previous_sessions_override() {
        let (ctx, dir) = minimal_core();
        // E5S4: the default model set is the upstream four (the full
        // registry is reachable only through the active-set override).
        let full: Vec<String> = tools::default_tool_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        assert!(
            full.iter().any(|n| n == "write"),
            "the built-ins include write"
        );
        // Session 1: the core-ext (the plan-mode pattern) filters the
        // model's tool set through the REAL host target.
        let host = crate::coreext::CoreExtHost::new(ctx.clone(), std::collections::BTreeMap::new());
        let plan_set = json!(["bash", "read", "grep", "find", "ls", "questionnaire"]);
        host.set_active_tools("plan-mode", &plan_set);
        let filtered = merged_tool_names(&ctx);
        assert!(filtered.iter().any(|n| n == "bash"), "{filtered:?}");
        assert!(
            !filtered.iter().any(|n| n == "write" || n == "edit"),
            "the plan filter is in flight: {filtered:?}"
        );
        // The extension faults while the filter is in flight (trigger b):
        // its restore never runs.
        //
        // Session 2 starts: the core resets before the `session_start`
        // fan-out — the model's declarations go back to the FULL
        // built-in set (no plan-mode residue).
        reset_active_tools(&ctx);
        let resumed = merged_tool_names(&ctx);
        assert_eq!(
            resumed, full,
            "the default built-in set, in the core's built-in order"
        );
        assert!(
            resumed.iter().any(|n| n == "write" || n == "edit"),
            "the plan-disabled tools are back: {resumed:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tool_search_limit_tests {
    use super::tool_search_limit;
    use serde_json::json;

    /// E5S15 bug round 1 (MED): upstream checks `Number.isInteger(max)` on
    /// a JS double — `8.0` IS an integer and the tool's own schema says
    /// `"type": "number"`. An integral float (a float-serializing
    /// gateway's `8`) must behave like `8`, and a huge integral float
    /// (`1e19`, upstream-valid) must be accepted via the saturating cast
    /// instead of erroring.
    #[test]
    fn integral_floats_and_huge_values_are_accepted() {
        assert_eq!(tool_search_limit(&json!({"limit": 8})).unwrap(), 8);
        // The bug: `as_i64()` is None for ANY float representation.
        assert_eq!(tool_search_limit(&json!({"limit": 8.0})).unwrap(), 8);
        assert_eq!(tool_search_limit(&json!({"limit": 1.0})).unwrap(), 1);
        // Upstream `Number.isInteger(1e19)` is true — the saturating cast
        // accepts it instead of erroring.
        assert_eq!(
            tool_search_limit(&json!({"limit": 1e19})).unwrap(),
            i64::MAX
        );
        // Absent limit → the upstream default.
        assert_eq!(tool_search_limit(&json!({})).unwrap(), 8);
    }

    /// Genuinely invalid limits keep the typed error (upstream throws
    /// `limit must be a positive integer`).
    #[test]
    fn non_integral_non_positive_and_non_number_limits_error() {
        for bad in [
            json!({"limit": 8.5}),
            json!({"limit": 0}),
            json!({"limit": 0.0}),
            json!({"limit": -1}),
            json!({"limit": -1.0}),
            json!({"limit": "8"}),
            json!({"limit": true}),
        ] {
            let err = tool_search_limit(&bad).unwrap_err();
            assert_eq!(err, "limit must be a positive integer", "{bad}");
        }
    }
}

/// WP11/E5S14: the in-process custom-tool seam (upstream `customTools`) —
/// registration, declaration and execution through the normal tool
/// pipeline. The embedding SDK's e2e (sdk-e2e/) drives the full flow; these
/// pin the core seam itself.
#[cfg(test)]
mod wp11_custom_tool_tests {
    use super::*;
    use crate::tools::{CustomTool, CustomToolResult};

    fn hello_tool() -> CustomTool {
        CustomTool {
            name: "hello".to_string(),
            description: "say hello".to_string(),
            parameters: json!({"type": "object", "properties": {"name": {"type": "string"}}}),
            execute: Arc::new(|input: &Value| CustomToolResult {
                text: format!(
                    "hello {}",
                    input.get("name").and_then(Value::as_str).unwrap_or("?")
                ),
                is_error: false,
            }),
        }
    }

    #[tokio::test]
    async fn a_registered_custom_tool_is_declared_and_executes_in_process() {
        let (ctx, _dir) = super::wp1216_session_reset_tests::minimal_core();
        ctx.custom_tools.lock().unwrap().push(hello_tool());
        assert!(merged_tool_names(&ctx).contains(&"hello".to_string()));
        let (trm, _terminate) =
            execute_tool_call(&ctx, "c1", "hello", &json!({"name": "world"}), false)
                .await
                .unwrap();
        assert_eq!(crate::session::extract_text(&trm), "hello world");
    }

    #[tokio::test]
    async fn a_custom_tool_shadows_a_builtin() {
        // Upstream override semantics: the explicit registration replaces
        // the built-in of the same name (declaration + execution).
        let (ctx, _dir) = super::wp1216_session_reset_tests::minimal_core();
        ctx.custom_tools.lock().unwrap().push(CustomTool {
            name: "bash".to_string(),
            description: "shadow".to_string(),
            parameters: json!({"type": "object", "properties": {}}),
            execute: Arc::new(|_| CustomToolResult {
                text: "shadowed".to_string(),
                is_error: false,
            }),
        });
        let (trm, _terminate) =
            execute_tool_call(&ctx, "c1", "bash", &json!({"command": "true"}), false)
                .await
                .unwrap();
        assert_eq!(crate::session::extract_text(&trm), "shadowed");
    }

    // `minimal_core`'s BridgeRuntime needs a reactor context — async like
    // its sibling tests.
    #[tokio::test]
    async fn an_excluded_custom_tool_is_not_declared() {
        let (mut ctx, _dir) = super::wp1216_session_reset_tests::minimal_core();
        ctx.custom_tools.lock().unwrap().push(hello_tool());
        Arc::get_mut(&mut ctx).unwrap().tool_selection = Arc::new(tools::compute_tool_selection(
            None,
            None,
            Some(vec!["hello".to_string()]),
            false,
            false,
        ));
        assert!(!merged_tool_names(&ctx).contains(&"hello".to_string()));
    }
}
