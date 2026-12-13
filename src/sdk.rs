//! WP11/E5S14: the in-process embedding SDK — the Rust counterpart of the
//! upstream `createAgentSession` TypeScript SDK (the repo's
//! [`docs/sdk.md`](../../docs/sdk.md) documents the surface with a runnable
//! example).
//!
//! A program embeds an agent session **in-process** — no spawned pi-rust
//! process, no RPC transport: [`create_session`] builds a `Core` from the
//! existing agent machinery (the same one the CLI drives), runs it on tokio
//! tasks and hands the host a typed event stream plus the
//! prompt/steer/abort/model/tool/session surface. The SDK is a thin layer:
//! no fork of the agent loop — only the seam the core was missing (the
//! in-process [`CustomTool`] registry, [`register_tool`](AgentSession::register_tool)).
//!
//! # Surface map (upstream sdk.md → Rust)
//!
//! | upstream (TypeScript)         | here                                              |
//! | ----------------------------- | ------------------------------------------------- |
//! | `createAgentSession(options)` | [`create_session`] / [`resume_session`]           |
//! | `session.prompt(text)`        | [`AgentSession::prompt`] (resolves when the run settles) |
//! | `session.steer` / `.followUp` | [`AgentSession::steer`] / [`AgentSession::follow_up`] |
//! | `session.abort()`             | [`AgentSession::abort`] (v0: typed error while running) |
//! | `session.subscribe(cb)`       | [`AgentSession::events`] (typed [`AgentEvent`] stream) |
//! | `customTools`                 | [`AgentSession::register_tool`] + [`CustomTool`]  |
//! | `tools`/`excludeTools`/...    | [`SessionOptions`] (the startup tool selection)   |
//! | `session.model` / `.thinkingLevel` | [`AgentSession::model`] / [`AgentSession::thinking_level`] (+ setters) |
//! | `/export` (HTML/JSONL)        | [`AgentSession::export`]                          |
//! | `session.dispose()`           | [`AgentSession::dispose`]                         |
//!
//! # Documented v0 deviations (the same ones the RPC surface carries —
//! [`docs/rpc.md`](../../docs/rpc.md))
//!
//! - **No abort primitive**: the run loop is not cancellable — `abort()`
//!   answers the typed [`Error::Unsupported`] while a turn is in progress
//!   and is a no-op while idle.
//! - **No mid-turn steering**: `steer`/`follow_up` queue the message as the
//!   next sequential run.
//! - **No thinking-level clamping**: [`AgentSession::set_thinking_level`]
//!   applies the level as given (the RPC surface clamps to the model's
//!   supported levels).
//! - **Synchronous custom-tool executors** (see [`CustomTool`]).
//! - Rust-only run: no sidecar/extension peers, no MCP servers, no skill
//!   discovery (the `BridgeClient::dead` path of WP-1210).
//! - Context discovery and the `bash` tool follow the **host process's**
//!   working directory — [`SessionOptions::cwd`] records the workspace in
//!   the session (header/session grouping) but cannot chdir the process
//!   (process-global state is not safe to swap per session).
//!
//! # Runtime
//!
//! Everything here needs a tokio runtime context (the session runs on
//! spawned tasks). Call [`AgentSession::events`] once before prompting
//! (events buffer in the channel until received) and
//! [`AgentSession::dispose`] — or drop the session — when done.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::agent::{Core, EventLog, Item, OutputMode, QueuedUser};
use crate::session::Session;
use crate::tools;

pub use crate::tools::{CustomTool, CustomToolResult};

/// The SDK error type — every fallible SDK call answers this.
#[derive(Debug)]
pub enum Error {
    /// `prompt()` while a run is in flight — use `steer()`/`follow_up()`
    /// (upstream: a prompt without an explicit streaming behavior refuses
    /// rather than guesses).
    Busy,
    /// The agent loop is not running (it exited, a run failed, or the
    /// session was disposed).
    NotRunning,
    /// The operation is not supported in v0 (abort while a turn is in
    /// progress — the run loop is not cancellable).
    Unsupported(String),
    /// A run failed; the message is the stream's `errorMessage`.
    Run(String),
    /// A configuration or I/O failure (session file, model switch, export,
    /// tool registration).
    Config(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Busy => write!(
                f,
                "a run is in flight — use steer()/follow_up() instead of prompt()"
            ),
            Error::NotRunning => write!(f, "the agent loop is not running"),
            Error::Unsupported(m) | Error::Config(m) => write!(f, "{m}"),
            Error::Run(m) => write!(f, "agent run failed: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl std::fmt::Debug for AgentSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSession")
            .field("session_id", &self.ctx.session.id())
            .field("model", &self.model())
            .finish()
    }
}

/// The session export format ([`AgentSession::export`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    /// The upstream JSONL session format (the session file's own format).
    Jsonl,
    /// The standalone HTML presentation (the `/export` html shape).
    Html,
}

/// The creation options (the upstream `createAgentSession` options — the
/// E5S14 subset).
#[derive(Debug, Default)]
pub struct SessionOptions {
    /// The workspace directory recorded in the session (header, session
    /// grouping — upstream `cwd`). v0: context discovery and the `bash`
    /// tool follow the host process's working directory (see the module
    /// docs). Default: the host process's current directory.
    pub cwd: Option<PathBuf>,
    /// The agent dir (credential resolution for [`AgentSession::set_model`]).
    /// Default: `PI_CODING_AGENT_DIR`, else `~/.pi/agent` (the CLI
    /// resolution, minus the `--agent-dir` flag).
    pub agent_dir: Option<PathBuf>,
    /// The persistent session file. `None` = an in-memory session;
    /// `Some(path)` = a NEW session at `path` (the file must not exist —
    /// [`resume_session`] reopens one).
    pub session_file: Option<PathBuf>,
    /// `(provider, model id)` — applied at creation through the same path
    /// as [`AgentSession::set_model`] (registry validation + credential
    /// resolution from the agent dir). `None` = the `fake` test model (the
    /// scripted driver or the echo — see [`model_script`](Self::model_script)).
    pub model: Option<(String, String)>,
    /// The thinking level (e.g. `"high"`), applied at creation (not
    /// clamped — see the module docs).
    pub thinking_level: Option<String>,
    /// The startup tool selection (upstream `tools`/`defaultTools`).
    pub tools: Option<Vec<String>>,
    /// Upstream `excludeTools`.
    pub exclude_tools: Option<Vec<String>>,
    /// Upstream `noTools`.
    pub no_tools: bool,
    /// Upstream `noBuiltinTools`.
    pub no_builtin_tools: bool,
    /// WP-1102 project trust (gates the project `.pi/` resources in the
    /// discovery). Default `false` — the embedder decides.
    pub project_trusted: bool,
    /// Scripted fake-model turns — the `--scenario` `model_scripts` steps
    /// format (`{"text": ...}` / `{"tool_call": {"name", "input"}}`). Used
    /// when no live provider is configured; each run replays the script from
    /// the start (the fake driver is per-run), an empty script = the echo
    /// driver. Ignored once a live provider is active (`model`/`set_model`).
    /// This is the test double upstream's SDK tests drive through a
    /// model-runtime override.
    pub model_script: Vec<Value>,
}

/// A typed agent event — the mirror of the NDJSON/RPC wire shapes (the
/// `--mode rpc` event stream, [`docs/rpc.md`](../../docs/rpc.md)). Anything
/// the typed mirror does not cover yet arrives as [`AgentEvent::Other`]
/// (the raw wire value) — the stream stays forward-compatible.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// `{"type":"agent_start"}`.
    AgentStart,
    /// `{"type":"turn_start"}`.
    TurnStart,
    /// `{"type":"message_start","message":{...}}`.
    MessageStart { message: Value },
    /// `{"type":"message_update","assistantMessageEvent":{...}}` — the raw
    /// upstream assistant-message event (text deltas, tool-call deltas,
    /// thinking deltas). [`AgentEvent::text_delta`] extracts the text-delta
    /// convenience shape.
    MessageUpdate { assistant_message_event: Value },
    /// `{"type":"message_end","message":{...}}` — a failed run's end carries
    /// `stopReason:"error"` + `errorMessage`.
    MessageEnd { message: Value },
    /// `{"type":"tool_execution_start","toolCallId","toolName","args"}` —
    /// the tool call the model requested, about to execute.
    ToolCall {
        id: String,
        name: String,
        args: Value,
    },
    /// `{"type":"tool_execution_update",...}` (the RPC shape: the partial
    /// result of a long-running tool).
    ToolCallUpdate {
        id: String,
        name: String,
        partial_result: Value,
    },
    /// `{"type":"tool_execution_end","toolCallId","toolName","result",
    /// "isError","durationMs"}` — the tool result.
    ToolResult {
        id: String,
        name: String,
        is_error: bool,
        result: Value,
        duration_ms: u64,
    },
    /// `{"type":"turn_end","message","toolResults"}`.
    TurnEnd { message: Value, tool_results: Value },
    /// `{"type":"agent_end","messages","willRetry"}`.
    AgentEnd {
        messages: Vec<Value>,
        will_retry: bool,
    },
    /// `{"type":"agent_settled","aborted"}` — the run's end gate (the RPC
    /// shape; the Json contract ends at `agent_end`). `prompt()` resolves
    /// on it.
    AgentSettled { aborted: bool },
    /// Any wire event the typed mirror does not cover yet (the raw value).
    Other(Value),
}

fn field(v: &Value, key: &str) -> Value {
    v.get(key).cloned().unwrap_or(Value::Null)
}

fn field_str(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

impl AgentEvent {
    /// The text-delta convenience: `Some((content_index, delta))` for a
    /// `message_update` carrying `assistantMessageEvent.type ==
    /// "text_delta"`.
    pub fn text_delta(&self) -> Option<(u32, &str)> {
        match self {
            AgentEvent::MessageUpdate {
                assistant_message_event,
            } if assistant_message_event.get("type").and_then(Value::as_str)
                == Some("text_delta") =>
            {
                Some((
                    assistant_message_event
                        .get("contentIndex")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32,
                    assistant_message_event
                        .get("delta")
                        .and_then(Value::as_str)?,
                ))
            }
            _ => None,
        }
    }

    fn from_value(v: Value) -> Self {
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "agent_start" => AgentEvent::AgentStart,
            "turn_start" => AgentEvent::TurnStart,
            "message_start" => AgentEvent::MessageStart {
                message: field(&v, "message"),
            },
            "message_update" => AgentEvent::MessageUpdate {
                assistant_message_event: field(&v, "assistantMessageEvent"),
            },
            "message_end" => AgentEvent::MessageEnd {
                message: field(&v, "message"),
            },
            "tool_execution_start" => AgentEvent::ToolCall {
                id: field_str(&v, "toolCallId"),
                name: field_str(&v, "toolName"),
                args: field(&v, "args"),
            },
            "tool_execution_update" => AgentEvent::ToolCallUpdate {
                id: field_str(&v, "toolCallId"),
                name: field_str(&v, "toolName"),
                partial_result: field(&v, "partialResult"),
            },
            "tool_execution_end" => AgentEvent::ToolResult {
                id: field_str(&v, "toolCallId"),
                name: field_str(&v, "toolName"),
                is_error: v.get("isError").and_then(Value::as_bool).unwrap_or(false),
                result: field(&v, "result"),
                duration_ms: v.get("durationMs").and_then(Value::as_u64).unwrap_or(0),
            },
            "turn_end" => AgentEvent::TurnEnd {
                message: field(&v, "message"),
                tool_results: field(&v, "toolResults"),
            },
            "agent_end" => AgentEvent::AgentEnd {
                messages: v
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                will_retry: v.get("willRetry").and_then(Value::as_bool).unwrap_or(false),
            },
            "agent_settled" => AgentEvent::AgentSettled {
                aborted: v.get("aborted").and_then(Value::as_bool).unwrap_or(false),
            },
            _ => AgentEvent::Other(v),
        }
    }
}

/// One run slot: the `agent_settled` resolution channel (the FIFO
/// alignment — see [`AgentSession::slots`]).
type RunSlot = oneshot::Sender<Result<(), String>>;

/// An embedded agent session (the upstream `AgentSession`).
///
/// Constructed by [`create_session`]/[`resume_session`]; drive it with
/// [`prompt`](Self::prompt) and friends. The session owns the core: dropping
/// it stops the agent loop best-effort — prefer [`dispose`](Self::dispose)
/// for a clean, awaited stop.
pub struct AgentSession {
    ctx: Arc<Core>,
    /// The scripted fake-model steps (see [`SessionOptions::model_script`]).
    script: Vec<Value>,
    /// The typed event stream (handed out once — [`events`](Self::events)).
    events_rx: Mutex<Option<mpsc::UnboundedReceiver<AgentEvent>>>,
    /// One slot per sent run, FIFO: [`prompt`](Self::prompt) pushes a
    /// waiter, the queue methods push a discarded sender, and every
    /// `agent_settled` pops one — the alignment is what makes a prompt
    /// resolve on ITS run even when steered input is interleaved.
    slots: Arc<Mutex<VecDeque<RunSlot>>>,
    /// The agent loop's exit signal (taken by [`dispose`](Self::dispose)).
    done_rx: Mutex<Option<oneshot::Receiver<()>>>,
}

impl AgentSession {
    /// Take the typed event stream (exactly once — the house pattern of
    /// `EventLog::subscribe`). Events buffer in the channel until received;
    /// call this before prompting.
    pub fn events(&mut self) -> mpsc::UnboundedReceiver<AgentEvent> {
        self.events_rx
            .lock()
            .unwrap()
            .take()
            .expect("the SDK event stream is subscribed exactly once")
    }

    /// Send a user message and resolve when its run settles (upstream:
    /// `prompt()` resolves after the run completes, including automatic
    /// retries). A failed run answers [`Error::Run`] with the stream's
    /// `errorMessage`. While a run is in flight this refuses with
    /// [`Error::Busy`] — use [`steer`](Self::steer)/[`follow_up`](Self::follow_up)
    /// (upstream: a prompt without an explicit streaming behavior refuses
    /// rather than guesses).
    pub async fn prompt(&self, text: &str) -> Result<(), Error> {
        let rx = {
            // Liveness first (bug round 1 #1): a dead loop cannot come back,
            // so stale slots (a queued steer dropped when its run failed —
            // the settled event popped only one of the two) must not wedge
            // the session into a permanent `Busy`.
            if self.ctx.done.lock().unwrap().is_none() {
                return Err(Error::NotRunning);
            }
            let mut slots = self.slots.lock().unwrap();
            if !slots.is_empty() {
                return Err(Error::Busy);
            }
            let (tx, rx) = oneshot::channel();
            slots.push_back(tx);
            rx
        };
        if self.send_user(text).is_err() {
            self.slots.lock().unwrap().pop_front();
            return Err(Error::NotRunning);
        }
        match rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(Error::Run(message)),
            // The loop died without settling this run: the session is gone.
            Err(_) => Err(Error::NotRunning),
        }
    }

    /// Queue a message for the next sequential run (upstream `steer`). v0
    /// delivers queued input as sequential runs — the disposition is always
    /// "queued" (the documented deviation; docs/rpc.md). Refuses with
    /// [`Error::NotRunning`] when the agent loop is dead.
    pub fn steer(&self, text: &str) -> Result<(), Error> {
        self.queue_user(text)
    }

    /// Queue a message for the run AFTER the queued ones (upstream
    /// `followUp`) — identical delivery in v0 (sequential runs).
    pub fn follow_up(&self, text: &str) -> Result<(), Error> {
        self.queue_user(text)
    }

    /// Stop the active operation (upstream `abort()`). v0 has no abort
    /// primitive — the run loop is not cancellable: while a turn is in
    /// flight this answers the same typed error the RPC surface reports;
    /// while idle it is a no-op.
    pub fn abort(&self) -> Result<(), Error> {
        // Liveness first (bug round 1 #1): a dead loop is idle — stale slots
        // must not answer `Unsupported` forever.
        if self.ctx.done.lock().unwrap().is_none() {
            return Ok(());
        }
        if !self.slots.lock().unwrap().is_empty() {
            return Err(Error::Unsupported(
                "abort is not supported while a turn is in progress (v0: the run loop is not cancellable)"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Switch the active model (upstream `setModel`; the RPC `set_model`).
    /// Validates against the model registry and resolves the provider
    /// credentials from the agent dir — a failure (unknown model, missing
    /// credential) answers [`Error::Config`].
    pub fn set_model(&self, provider: &str, model_id: &str) -> Result<(), Error> {
        crate::agent::set_model_apply(&self.ctx, provider, model_id).map_err(Error::Config)
    }

    /// The active model `(provider, id)`.
    pub fn model(&self) -> (Option<String>, Option<String>) {
        let m = self.ctx.model.lock().unwrap();
        (
            m.0.get("provider")
                .and_then(Value::as_str)
                .map(str::to_string),
            m.0.get("id").and_then(Value::as_str).map(str::to_string),
        )
    }

    /// Set the thinking level (upstream `setThinkingLevel`). v0 applies the
    /// level as given — no clamping to the model's supported levels (the
    /// RPC surface clamps; documented deviation).
    pub fn set_thinking_level(&self, level: &str) {
        crate::agent::set_thinking_level_apply(&self.ctx, Some(level));
    }

    /// The active thinking level (`"off"` when unset — the RPC shape).
    pub fn thinking_level(&self) -> String {
        self.ctx
            .model
            .lock()
            .unwrap()
            .1
            .clone()
            .unwrap_or_else(|| "off".to_string())
    }

    /// Register an in-process tool (upstream `customTools`): the agent loop
    /// executes it through the normal tool pipeline (the `tool_call` hooks,
    /// permission checks, tool_call/tool_result events) and declares it to
    /// the model on the next request. A duplicate name refuses with
    /// [`Error::Config`]; a name matching a built-in shadows it (upstream
    /// override semantics).
    pub fn register_tool(&self, tool: CustomTool) -> Result<(), Error> {
        if tool.name.trim().is_empty() {
            return Err(Error::Config("a custom tool needs a non-empty name".into()));
        }
        let mut registered = self.ctx.custom_tools.lock().unwrap();
        if registered.iter().any(|t| t.name == tool.name) {
            return Err(Error::Config(format!(
                "the tool '{}' is already registered",
                tool.name
            )));
        }
        registered.push(tool);
        Ok(())
    }

    /// The model-visible tool names (the merged registry — built-ins + MCP +
    /// extension + custom — under the startup selection; upstream
    /// `getActiveToolNames()`).
    pub fn active_tool_names(&self) -> Vec<String> {
        crate::agent::merged_tool_names(&self.ctx)
    }

    /// The conversation so far (the session transcript).
    pub fn messages(&self) -> Vec<Value> {
        self.ctx.session.transcript()
    }

    /// The last assistant text (upstream `getLastAssistantText()`).
    pub fn last_assistant_text(&self) -> Option<String> {
        self.ctx
            .session
            .transcript()
            .iter()
            .rev()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
            .map(crate::session::extract_text)
            .filter(|t| !t.is_empty())
    }

    /// Export the session (upstream `/export`; the RPC `export_jsonl`/
    /// `export_html`). `path: None` = the store's default location.
    pub fn export(&self, format: ExportFormat, path: Option<&Path>) -> Result<PathBuf, Error> {
        let format = match format {
            ExportFormat::Jsonl => "jsonl",
            ExportFormat::Html => "html",
        };
        crate::agent::session_export_apply(&self.ctx, format, path.map(|p| p.display().to_string()))
            .map_err(Error::Config)
    }

    /// Stop the session (upstream `dispose()`): stops the agent loop after
    /// the queued runs drain (v0 has no abort — a run in flight completes),
    /// waiting up to 10 s for the exit signal. Pending `prompt()` calls
    /// resolve with [`Error::NotRunning`] (a crashed loop would never
    /// settle them). Dropping the session sends the stop best-effort.
    pub async fn dispose(&mut self) {
        self.slots.lock().unwrap().clear();
        let _ = self.ctx.msg_tx.send(Item::End);
        // The guard drops before the await (the lock is not held across it).
        let done = self.done_rx.lock().unwrap().take();
        if let Some(rx) = done {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), rx).await;
        }
    }

    /// Queue a user item ([`steer`](Self::steer)/[`follow_up`](Self::follow_up)):
    /// the liveness gate + a discarded FIFO slot (the alignment for
    /// `prompt`'s waiter).
    fn queue_user(&self, text: &str) -> Result<(), Error> {
        {
            let mut slots = self.slots.lock().unwrap();
            if self.ctx.done.lock().unwrap().is_none() {
                return Err(Error::NotRunning);
            }
            let (tx, rx) = oneshot::channel();
            // A queued run has no waiter — the slot only keeps the FIFO
            // alignment with the `agent_settled` events.
            drop(rx);
            slots.push_back(tx);
        }
        self.send_user(text).inspect_err(|_| {
            // The send failed (dead loop): give the slot back.
            self.slots.lock().unwrap().pop_front();
        })?;
        Ok(())
    }

    fn send_user(&self, text: &str) -> Result<(), Error> {
        self.ctx
            .msg_tx
            .send(Item::User(QueuedUser {
                text: text.to_string(),
                source: "sdk",
                steps: self.script.clone(),
                images: Vec::new(),
                compact_summary: crate::model::DEFAULT_COMPACT_SUMMARY.to_string(),
                custom_trigger: None,
            }))
            .map_err(|_| Error::NotRunning)
    }
}

impl Drop for AgentSession {
    fn drop(&mut self) {
        // Best effort (Drop cannot await): the loop drains the queued items,
        // then exits — `dispose` is the clean, awaited stop.
        let _ = self.ctx.msg_tx.send(Item::End);
    }
}

/// Create a new session (upstream `createAgentSession`).
/// [`SessionOptions::session_file`] names the persistent session file (must
/// not exist yet — [`resume_session`] reopens one); `None` = an in-memory
/// session. Needs a tokio runtime context.
pub async fn create_session(opts: SessionOptions) -> Result<AgentSession, Error> {
    let cwd = resolve_cwd(&opts)?;
    let session = match &opts.session_file {
        Some(path) => {
            if path.exists() {
                return Err(Error::Config(format!(
                    "the session file {} already exists — use resume_session() to reopen it",
                    path.display()
                )));
            }
            Session::create(path.clone(), &cwd.display().to_string())
                .map_err(|e| Error::Config(format!("creating the session: {e:#}")))?
        }
        None => Session::in_memory(
            &cwd.display().to_string(),
            &uuid::Uuid::new_v4().to_string(),
        ),
    };
    // Bug round 1 #3: a failed build (invalid model, missing credential)
    // must not leave the just-created header-only file behind — the path
    // would be poisoned ("already exists") for a retry.
    let created_file = opts.session_file.clone();
    build_session(session, opts).inspect_err(|_| {
        if let Some(path) = &created_file {
            let _ = std::fs::remove_file(path);
        }
    })
}

/// Reopen a persisted session (upstream: the session manager's open/continue
/// path). [`SessionOptions`] applies like [`create_session`]'s — except
/// `session_file` (the reopened session IS the storage; ignored). Needs a
/// tokio runtime context.
pub async fn resume_session(path: PathBuf, opts: SessionOptions) -> Result<AgentSession, Error> {
    let session = Session::load(&path)
        .map_err(|e| Error::Config(format!("loading the session {}: {e:#}", path.display())))?;
    build_session(session, opts)
}

fn build_session(session: Session, opts: SessionOptions) -> Result<AgentSession, Error> {
    let cwd = resolve_cwd(&opts)?;
    let agent_dir = opts.agent_dir.clone().unwrap_or_else(default_agent_dir);
    // WP-1210's Rust-only run: a dead bridge client + no peers — no sidecar
    // process, no extension peers (the SDK is the in-process counterpart;
    // the extension surface stays out of the E5S14 scope).
    let (dead, sidecar_events) = crate::client::BridgeClient::dead();
    let (rt, events, _ready) = crate::bridge::BridgeRuntime::new(
        crate::coreext::placeholder_registry(),
        Arc::new(dead),
        sidecar_events,
        "sidecar".into(),
        Vec::new(),
    );
    let (mcp, _warnings) = crate::mcp::McpHost::new(None, &cwd);
    let log = EventLog::start(false);
    // The TUI-style event stream has no consumer in an SDK session — drain
    // it (an unsubscribed receiver would queue every event for the session's
    // lifetime).
    let mut sub = log.subscribe();
    tokio::spawn(async move { while sub.recv().await.is_some() {} });
    let (json_tx, json_rx) = mpsc::unbounded_channel();
    let (msg_tx, msg_rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = oneshot::channel();
    let (ui_tx, _ui_rx) = mpsc::unbounded_channel(); // headless: the default answers
    let (tools_sync_tx, tools_sync_rx) = mpsc::unbounded_channel();
    let ctx = Arc::new(Core {
        rt: Arc::new(rt),
        // Rpc: the fullest upstream event shapes + the `agent_settled` idle
        // gate (the Json contract ends at `agent_end`).
        out_mode: OutputMode::Rpc,
        text_final: Arc::default(),
        json_tx: Some(json_tx),
        session: Arc::new(session),
        models_json: Arc::default(),
        plugins: Arc::default(),
        registry_slot: Arc::default(),
        skills: Arc::new(Vec::new()),
        log,
        fail: Arc::default(),
        // The `fake` test model until `opts.model`/`set_model` swaps in a
        // live provider (the scripted driver runs off `provider: None`).
        model: Arc::new(Mutex::new((
            json!({"provider": "fake", "id": "fake"}),
            None,
        ))),
        msg_tx: msg_tx.clone(),
        done: Mutex::new(Some(done_tx)),
        provider: Arc::new(Mutex::new(None)),
        agent_dir: Arc::new(agent_dir),
        usage_total: Arc::default(),
        run_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        cost_total: Arc::default(),
        tui: false,
        project_trusted: opts.project_trusted,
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
        tool_selection: Arc::new(tools::compute_tool_selection(
            None,
            opts.tools.clone(),
            opts.exclude_tools.clone(),
            opts.no_tools,
            opts.no_builtin_tools,
        )),
        self_weak: OnceLock::new(),
        queue_modes: Arc::new(Mutex::new((
            "one-at-a-time".to_string(),
            "one-at-a-time".to_string(),
        ))),
        auto_compaction: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        is_compacting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        custom_tools: Mutex::new(Vec::new()),
    });
    // The codemode nested-call deadline race needs the self-reference (the
    // CLI sets it the same way right after construction).
    let _ = ctx.self_weak.set(Arc::downgrade(&ctx));
    // The creation-time model + thinking level (the same apply path the RPC
    // `set_model` uses — validation + credential resolution + persistence).
    if let Some((provider, model_id)) = &opts.model {
        crate::agent::set_model_apply(&ctx, provider, model_id).map_err(Error::Config)?;
    }
    if let Some(level) = &opts.thinking_level {
        crate::agent::set_thinking_level_apply(&ctx, Some(level));
    }
    tokio::spawn(crate::agent::event_task(events, tools_sync_rx, ctx.clone()));
    tokio::spawn(crate::agent::agent_task(ctx.clone(), msg_rx));
    // The event pump: the upstream-shaped wire lines -> the typed stream +
    // the run-slot resolution.
    let (user_tx, user_rx) = mpsc::unbounded_channel();
    let slots: Arc<Mutex<VecDeque<RunSlot>>> = Arc::new(Mutex::new(VecDeque::new()));
    tokio::spawn(event_pump(json_rx, user_tx, slots.clone()));
    Ok(AgentSession {
        ctx,
        script: opts.model_script,
        events_rx: Mutex::new(Some(user_rx)),
        slots,
        done_rx: Mutex::new(Some(done_rx)),
    })
}

/// The wire pump: parse each upstream-shaped line into the typed mirror,
/// forward it to the host's stream, and resolve the run slots on
/// `agent_settled` (the error message captured from the failed run's
/// `message_end`).
async fn event_pump(
    mut json_rx: mpsc::UnboundedReceiver<(String, Option<oneshot::Sender<()>>)>,
    user_tx: mpsc::UnboundedSender<AgentEvent>,
    slots: Arc<Mutex<VecDeque<RunSlot>>>,
) {
    let mut pending_error: Option<String> = None;
    while let Some((line, ack)) = json_rx.recv().await {
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let event = AgentEvent::from_value(value);
        match &event {
            AgentEvent::MessageEnd { message }
                if message.get("stopReason").and_then(Value::as_str) == Some("error") =>
            {
                pending_error = Some(
                    message
                        .get("errorMessage")
                        .and_then(Value::as_str)
                        .unwrap_or("the agent run failed")
                        .to_string(),
                );
            }
            AgentEvent::AgentSettled { .. } => {
                let outcome = match pending_error.take() {
                    Some(message) => Err(message),
                    None => Ok(()),
                };
                if let Some(slot) = slots.lock().unwrap().pop_front() {
                    let _ = slot.send(outcome);
                }
            }
            _ => {}
        }
        let _ = user_tx.send(event);
    }
}

fn resolve_cwd(opts: &SessionOptions) -> Result<PathBuf, Error> {
    match &opts.cwd {
        Some(cwd) => Ok(cwd.clone()),
        None => {
            std::env::current_dir().map_err(|e| Error::Config(format!("resolving the cwd: {e}")))
        }
    }
}

fn default_agent_dir() -> PathBuf {
    // The CLI resolution (minus the `--agent-dir` flag): env, else
    // `~/.pi/agent`.
    let home = std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    crate::config::resolve_agent_dir(
        None,
        std::env::var("PI_CODING_AGENT_DIR").ok().as_deref(),
        &home,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wire_shapes_parse_into_the_typed_mirror() {
        let start = AgentEvent::from_value(json!({
            "type": "tool_execution_start",
            "toolCallId": "c1", "toolName": "hello", "args": {"name": "world"}
        }));
        assert!(
            matches!(start, AgentEvent::ToolCall { ref id, ref name, .. }
            if id == "c1" && name == "hello")
        );
        let end = AgentEvent::from_value(json!({
            "type": "tool_execution_end", "toolCallId": "c1", "toolName": "hello",
            "result": {"content": []}, "isError": true, "durationMs": 12
        }));
        assert!(matches!(
            end,
            AgentEvent::ToolResult {
                is_error: true,
                duration_ms: 12,
                ..
            }
        ));
        let settled = AgentEvent::from_value(json!({"type": "agent_settled", "aborted": false}));
        assert!(matches!(
            settled,
            AgentEvent::AgentSettled { aborted: false }
        ));
        // Unknown shapes stay reachable (forward compatibility).
        let other = AgentEvent::from_value(json!({"type": "brand_new", "x": 1}));
        assert!(matches!(other, AgentEvent::Other(_)));
    }

    #[test]
    fn the_text_delta_helper_extracts_the_delta() {
        let ev = AgentEvent::from_value(json!({
            "type": "message_update",
            "assistantMessageEvent": {"type": "text_delta", "contentIndex": 2, "delta": "hi"}
        }));
        assert_eq!(ev.text_delta(), Some((2, "hi")));
        let turn = AgentEvent::from_value(json!({"type": "turn_end"}));
        assert_eq!(turn.text_delta(), None);
    }
}
