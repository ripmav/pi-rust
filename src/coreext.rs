//! WP-1210: in-process core-extension loading (ADR 0006) — the core side of
//! the core-extension ABI.
//!
//! After config + trust resolution and BEFORE the first session event, the
//! core resolves the packed `core-ext/` dir ([`find_core_ext_dir`] — the
//! `PI_RUST_CORE_EXT_DIR` override, then cwd-upward, then the executable's
//! dir — the `find_sidecar` pattern) and loads it through
//! [`CoreExtRegistry::load`]: the manifest sha256 + `apiVersion` are
//! verified, the libraries are `dlopen`ed in name order, and the registry's
//! in-core slot becomes FIRST in the architecture order (core extensions →
//! sidecar → user peers). A faulted library is skipped + logged; the session
//! continues.
//!
//! [`CoreExtHost`] is the core's [`CoreHost`] impl: the vtable targets
//! dispatch into the real core (session, MCP host, TUI, model switching,
//! nested tool execution). The `Core → runtime → registry → host → Core`
//! `Arc` cycle is process-lifetime (the core is never dropped) — the same
//! pattern as the provider-plugin drivers' `ctx` capture.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;

use pi_ext::host::{CoreExtRegistry, CoreHost};

use crate::agent::{execute_tool_call, set_model_apply, set_thinking_level_apply, Core, Item};
use crate::model::DEFAULT_COMPACT_SUMMARY;

/// Resolve the core-ext dir (the `find_sidecar` pattern): the
/// `PI_RUST_CORE_EXT_DIR` override (must exist), then upward from the
/// executable's dir, then from `cwd`. The exe dir is FIRST: a packed
/// release binary must find its own bundled `core-ext/` regardless of
/// cwd — a cwd-upward hit on the repo's `core-ext/` SOURCE dir (run from
/// a checkout, the release smoke's layout) would shadow the packed dir
/// and silently load nothing (v1.4.0 release smoke, 2026-12-02).
/// `None` = no core-ext dir at all — no core extensions. A dev-tree hit
/// (the repo's `core-ext/` source dirs carry no `libpi-ext-*` libraries)
/// loads nothing (the dev mode; e2e stages via the override).
pub fn find_core_ext_dir(cwd: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("PI_RUST_CORE_EXT_DIR") {
        let pb = PathBuf::from(&p);
        if pb.is_dir() {
            return Some(pb);
        }
        // A set-but-broken override must not vanish silently (one
        // diagnostic — the fact + the var name, the `find_sidecar`
        // style); the normal discovery (cwd-upward, executable dir)
        // still proceeds below.
        crate::corelog::line(&format!(
            "PI_RUST_CORE_EXT_DIR={p} is not a directory — no core extensions loaded"
        ));
    }
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            roots.push(d.to_path_buf());
        }
    }
    roots.push(cwd.to_path_buf());
    for root in roots {
        let mut dir = root;
        for _ in 0..6 {
            let cand = dir.join("core-ext");
            if cand.is_dir() {
                return Some(cand);
            }
            if !dir.pop() {
                break;
            }
        }
    }
    None
}

/// The placeholder in-core registry for `BridgeRuntime::new` (the cli
/// installs the loaded one via `set_core` right after the `Core` exists —
/// the `CoreExtHost` construction-order constraint). No extensions are
/// ever loaded from it; its only vtable path (a load-time MCP forward)
/// is a typed error.
pub fn placeholder_registry() -> Arc<CoreExtRegistry> {
    struct PlaceholderHost;
    impl CoreHost for PlaceholderHost {
        fn register_mcp_server(&self, _ext: &str, _name: &str, _cfg: &Value) -> Result<(), String> {
            Err("the core-ext registry is not loaded (placeholder)".into())
        }
    }
    CoreExtRegistry::empty(Box::new(PlaceholderHost))
}

/// The `initial_ctx` context seed (the ABI's `{ mode, hasUi, cwd, model,
/// thinkingLevel }` — the core target has no handshake, so the seed is the
/// only load-time context) + the core's active tool names at load time
/// (the `activeTools` seed — `pi.getActiveTools`'s starting point; the
/// port shadows it with its own `setActiveTools` calls).
fn context_seed(ctx: &Core, cwd: &Path) -> Value {
    let (model, thinking) = ctx.model.lock().unwrap().clone();
    json!({
        "mode": if ctx.tui { "tui" } else { "headless" },
        "hasUi": ctx.tui,
        "cwd": cwd.to_string_lossy(),
        "model": model,
        "thinkingLevel": thinking.map(Value::String).unwrap_or(Value::Null),
        "activeTools": active_tool_names(ctx),
        // TUI mode: the in-process extension's init lines (the `ready`
        // report, a rejected load-time MCP forward) land in the TUI log
        // file — a raw stderr write would leak onto the terminal before
        // the alt screen (usability audit 2026-12-03, P2-8). Headless:
        // `null` → stderr, as before.
        "logFile": ctx.tui.then(|| {
            ctx.agent_dir
                .join(crate::corelog::TUI_LOG_FILE)
                .to_string_lossy()
                .into_owned()
        }),
    })
}

/// The core's active tool names at a point in time (built-ins + the
/// core's MCP `direct` tools + the extensions' model-visible tools —
/// the `merged_tool_defs` universe, minus any `set_active_tools`
/// override in flight). The seed's `activeTools` value and the
/// `set_active_tools` host target both key off it.
fn active_tool_names(ctx: &Core) -> Vec<String> {
    crate::agent::merged_tool_names(ctx)
}

/// The resolved core-ext dir's packed-library check: any
/// `libpi-ext-*.so|dylib|dll` file. The pre-scan signal for the Rust-only
/// sidecar-skip rule (the dev tree's `core-ext/` source dirs carry no
/// packed libraries and never skip the sidecar — the built-ins stay).
pub fn has_packed_libraries(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|e| {
        e.file_name().to_str().is_some_and(|f| {
            f.starts_with("libpi-ext-")
                && (f.ends_with(".so") || f.ends_with(".dylib") || f.ends_with(".dll"))
        })
    })
}

/// Load the core extensions for this run (the WP-1210 startup step).
/// Returns (registry, the `core-ext/` dir when one was found, the startup
/// report lines — the cli logs each).
pub fn load_core_exts(
    ctx: &Arc<Core>,
    cwd: &Path,
    ext_flags: std::collections::BTreeMap<String, Value>,
) -> (Arc<CoreExtRegistry>, Option<PathBuf>, Vec<String>) {
    let Some(dir) = find_core_ext_dir(cwd) else {
        return (
            CoreExtRegistry::empty(Box::new(CoreExtHost::new(ctx.clone(), ext_flags))),
            None,
            Vec::new(),
        );
    };
    let host = Box::new(CoreExtHost::new(ctx.clone(), ext_flags));
    let (reg, report) = CoreExtRegistry::load(&dir, host, &context_seed(ctx, cwd));
    (reg, Some(dir), report)
}

/// The core's [`CoreHost`]: the vtable targets dispatch into the real core.
///
/// The threading contract (the ABI): a target runs on the CALLING thread —
/// a tokio worker for tool/command/stream paths, the TUI thread for pane
/// keys. Targets that need the async core (nested `execute_tool`) spawn a
/// task on the captured runtime handle and block the CALLING thread on its
/// answer (the dialog path does the same for TUI answers).
pub struct CoreExtHost {
    ctx: Arc<Core>,
    handle: tokio::runtime::Handle,
    /// Core-ext dialog id → answer sender (the TUI's answer path resolves
    /// these through the runtime's `send_ui_response`).
    ui_wait: Mutex<HashMap<String, std::sync::mpsc::Sender<Value>>>,
    /// The CLI extension flags (upstream `unknownFlags` — the cli's
    /// permissive `--name[=value]` collection), resolved by
    /// `get_flag` (the core-ext `pi.getFlag`).
    ext_flags: std::collections::BTreeMap<String, Value>,
}

impl CoreExtHost {
    /// `pub(crate)`: the cli's startup builds it inside `load_core_exts`;
    /// the active-set unit test (agent.rs) drives the real host target
    /// the same way (WP-1216 bug fix 2 pin).
    pub(crate) fn new(
        ctx: Arc<Core>,
        ext_flags: std::collections::BTreeMap<String, Value>,
    ) -> Self {
        // The host is built inside the main runtime (the cli's startup
        // async fn) — the handle is captured here, not per call.
        let handle = tokio::runtime::Handle::current();
        Self {
            ctx,
            handle,
            ui_wait: Mutex::new(HashMap::new()),
            ext_flags,
        }
    }

    /// The upstream no-UI default for a dialog method (the headless
    /// answer / the TUI-gone fallback — `ui_default`'s shapes).
    fn headless_default(&self, method: &str, req: &Value) -> Value {
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        if method == "confirm" {
            json!({"type":"extension_ui_response","id":id,"confirmed":false})
        } else {
            json!({"type":"extension_ui_response","id":id,"cancelled":true})
        }
    }

    /// A nested `execute_tool` round-trip: spawn the real
    /// `execute_tool_call` (the full tool_call decision → execute →
    /// tool_result pipeline, `barrier: false` — the nested path cannot
    /// answer its own ping) and block this thread on the `AgentToolResult`
    /// JSON (the `tool_call_request`'s `data` shape, `nested_tool`'s).
    fn execute_tool_blocking(&self, req: &Value) -> Value {
        let call_id = req
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or("nested")
            .to_string();
        let name = req
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
        let ctx = self.ctx.clone();
        let (tx, rx) = oneshot::channel();
        self.handle.spawn(async move {
            let data = match execute_tool_call(&ctx, &call_id, &name, &input, false).await {
                Ok((trm, _)) => {
                    let mut d = json!({
                        "content": trm.get("content").cloned().unwrap_or(json!([])),
                        "isError": trm.get("isError").cloned().unwrap_or(json!(false)),
                    });
                    if let Some(det) = trm.get("details") {
                        d["details"] = det.clone();
                    }
                    if let Some(s) = trm.get("structuredContent") {
                        d["structuredContent"] = s.clone();
                    }
                    d
                }
                Err(msg) => {
                    json!({"content":[{"type":"text","text":msg}],"details":{},"isError":true})
                }
            };
            let _ = tx.send(data);
        });
        // The calling thread blocks on the answer (the TUI thread for the
        // `--command` path, a worker for the model-driven path — the
        // multi-threaded runtime runs the task on another worker).
        rx.blocking_recv()
            .unwrap_or_else(|_| json!({"error": "execute_tool dropped"}))
    }

    /// A `pi.exec` round-trip (the host-side `ExecResult` JSON — the
    /// provider-plugin `exec` shape).
    fn exec(&self, req: &Value) -> Value {
        let command = match req.get("command").and_then(Value::as_str) {
            Some(c) => c.to_string(),
            None => return json!({"error": "exec: missing 'command'"}),
        };
        let args = req
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        match std::process::Command::new(&command).args(&args).output() {
            Ok(o) => json!({
                "stdout": String::from_utf8_lossy(&o.stdout),
                "stderr": String::from_utf8_lossy(&o.stderr),
                "code": o.status.code().unwrap_or(-1),
                "killed": false,
                "truncated": false,
            }),
            Err(e) => json!({"error": format!("exec {command}: {e}")}),
        }
    }
}

impl CoreHost for CoreExtHost {
    /// The host-side diagnostics (the fault mark, the collision and
    /// init-unwind lines): the core's log sink — stderr headless, the TUI
    /// log file in TUI mode (a raw `eprintln!` mid-session would corrupt
    /// the TUI frame, which is exactly where a mid-session fault lands).
    fn log(&self, line: &str) {
        crate::corelog::line(line);
    }

    /// The CLI value for `--<name>` (the core-ext `pi.getFlag`): the
    /// cli's permissive extension-flag collection (upstream
    /// `unknownFlags` — `--name=value`, `--name value`, a bare
    /// `--name` = `true`; last occurrence wins, the scan stops at
    /// `--`). `None` = no occurrence (the extension falls back to the
    /// registered default).
    fn get_flag(&self, name: &str) -> Option<Value> {
        self.ext_flags.get(name).cloned()
    }

    /// A load-time MCP forward: the core hosts the server itself (D13) —
    /// the sidecar's registration path is gone, so the core-ext path is
    /// the same `register_server` (the typed error is the vtable's error
    /// string; the extension logs it).
    fn register_mcp_server(&self, ext: &str, name: &str, config: &Value) -> Result<(), String> {
        let attribution = format!("core-ext:{ext}");
        self.ctx
            .mcp
            .register_server(name, config, Some(&attribution))
    }

    /// `ui_request`: dialog methods block on the TUI answer (or the
    /// timeout → the upstream default); fire-and-forget methods answer
    /// NULL — `notify` lands in the event log in BOTH modes (the
    /// sidecar's shape per mode — the TUI transcript line / the
    /// headless no-UI request line), the rest are dropped headless
    /// and ignored by the dialog channel in TUI.
    fn ui_request(&self, req: &Value) -> Option<Value> {
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let is_dialog = matches!(method, "select" | "confirm" | "input" | "editor");
        if !is_dialog {
            if method == "notify" {
                // The F&F display seam, parity with the sidecar's
                // `extension_ui_request` handling (`agent.rs`) in
                // BOTH modes: TUI — the event log IS the transcript
                // (`ℹ <message>`, the `apply_event` `notify` branch),
                // the sidecar's TUI arm emits the same
                // `kind: "notify"` line; headless — the sidecar's arm
                // is the generic no-UI request log (`ui_default`), so
                // the same line shape: ONE headless surface for "an
                // extension UI request with no UI to answer" (a TS
                // or a core extension).
                if self.ctx.tui {
                    self.ctx.log.emit(json!({
                        "kind": "notify",
                        "id": id,
                        "method": method,
                        "title": Value::Null,
                        "message": req.get("message").cloned().unwrap_or(Value::Null),
                        "statusKey": Value::Null,
                        "statusText": Value::Null,
                        "text": Value::Null,
                        "response": Value::Null,
                    }));
                } else {
                    // The `ui_default` line (`agent.rs`): F&F answer
                    // is null (no reply line over the bridge).
                    self.ctx.log.emit(json!({
                        "kind": "extension_ui_request",
                        "id": id,
                        "method": method,
                        "title": Value::Null,
                        "message": req.get("message").cloned().unwrap_or(Value::Null),
                        "response": Value::Null,
                    }));
                }
            } else if self.ctx.tui {
                // F&F display channel, parity with the sidecar's
                // `extension_ui_request` arm (`agent.rs`): the TUI
                // renders from the EVENT LOG (`setStatus` → the footer,
                // `setTitle`, `set_editor_text`); unknown F&F methods
                // (the `setWidget` the plan-mode port uses) land as
                // `extension_ui_request` lines — the sidecar's default
                // arm (recorded, not rendered).
                let kind = match method {
                    "setStatus" => "set_status",
                    "setTitle" => "set_title",
                    "set_editor_text" => "set_editor_text",
                    _ => "extension_ui_request",
                };
                self.ctx.log.emit(json!({"kind":kind,
                    "id": id,
                    "method": method,
                    "title": req.get("title").cloned().unwrap_or(Value::Null),
                    "message": req.get("message").cloned().unwrap_or(Value::Null),
                    "statusKey": req.get("statusKey").cloned().unwrap_or(Value::Null),
                    "statusText": req.get("statusText").cloned().unwrap_or(Value::Null),
                    "text": req.get("text").cloned().unwrap_or(Value::Null),
                    "response": Value::Null}));
            } else {
                // Headless: the `ui_default` line (the sidecar's shape
                // for an F&F request with no UI to render).
                self.ctx.log.emit(json!({"kind":"extension_ui_request",
                    "id": id,
                    "method": method,
                    "title": Value::Null,
                    "message": req.get("message").cloned().unwrap_or(Value::Null),
                    "response": Value::Null}));
            }
            return None;
        }
        if !self.ctx.tui {
            // Headless: the upstream no-UI default (the sidecar's
            // `ui_default` shapes).
            return Some(self.headless_default(method, req));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.ui_wait.lock().unwrap().insert(id.clone(), tx);
        if self.ctx.ui_tx.send(req.clone()).is_err() {
            self.ui_wait.lock().unwrap().remove(&id);
            return Some(self.headless_default(method, req));
        }
        let timeout_ms = req.get("timeout").and_then(Value::as_u64).unwrap_or(30_000);
        match rx.recv_timeout(Duration::from_millis(timeout_ms)) {
            Ok(resp) => Some(resp),
            Err(_) => {
                self.ui_wait.lock().unwrap().remove(&id);
                crate::corelog::line(&format!(
                    "[core] core-ext ui '{method}' ({id}): no answer in {timeout_ms} ms — upstream default applied"
                ));
                Some(self.headless_default(method, req))
            }
        }
    }

    fn send_user_message(&self, ext: &str, msg: &Value) {
        let Some(text) = msg.get("text").and_then(Value::as_str) else {
            return;
        };
        // WP-1216: upstream `sendMessage` — a `customType` message
        // persists as a `custom_message` (delivered to the conversation
        // of later runs; `display: true` ones stream to the UI) and
        // `triggerTurn` additionally enqueues the custom-triggered run
        // (`before_agent_start` `messageType: "custom"`). Without a
        // `customType` the legacy plain-user-message path stands.
        if let Some(custom_type) = msg.get("customType").and_then(Value::as_str) {
            crate::corelog::line(&format!(
                "[core] core-ext {ext} sent a {custom_type} custom message"
            ));
            let content: Vec<Value> = vec![json!({"type":"text","text":text})];
            let display = msg.get("display").and_then(Value::as_bool).unwrap_or(true);
            self.ctx
                .session
                .append_custom_message(custom_type, content, display);
            if display {
                // The display:true card streams like any message (TUI
                // transcript + NDJSON `message_start`/`message_end`).
                let wire = json!({"role":"custom","customType":custom_type,
                    "content":[{"type":"text","text":text}],"display":true,
                    "timestamp":crate::session::now_iso()});
                if self.ctx.rt.any_subscribed("message_start") {
                    self.ctx
                        .rt
                        .fan_out(json!({"type":"message_start","event":{"type":"message_start","message":wire.clone()}}));
                }
                if self.ctx.rt.any_subscribed("message_end") {
                    self.ctx
                        .rt
                        .fan_out(json!({"type":"message_end","event":{"type":"message_end","message":wire.clone()}}));
                }
                crate::agent::jemit(
                    &self.ctx,
                    json!({"type":"message_start","message":wire.clone()}),
                );
                crate::agent::jemit(&self.ctx, json!({"type":"message_end","message":wire}));
            }
            if msg.get("triggerTurn") == Some(&json!(true)) {
                // E5S5 bug round 2: mark the run active at acceptance (the
                // extension was told the message was sent) — the
                // session-swap guard sees it before the run starts.
                self.ctx
                    .run_active
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                if self
                    .ctx
                    .msg_tx
                    .send(Item::User(crate::agent::QueuedUser {
                        text: text.to_string(),
                        source: "extension",
                        steps: vec![],
                        images: vec![],
                        compact_summary: DEFAULT_COMPACT_SUMMARY.to_string(),
                        custom_trigger: Some(json!({"role":"custom","customType":custom_type,
                            "content":[{"type":"text","text":text}],"display":true})),
                    }))
                    .is_err()
                {
                    // The agent loop is gone: the turn will never run —
                    // don't leave the swap gate stuck.
                    self.ctx
                        .run_active
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    crate::corelog::line(
                        "[core] core-ext triggerTurn dropped — agent loop not running",
                    );
                }
            }
            return;
        }
        crate::corelog::line(&format!("[core] core-ext {ext} sent a user message"));
        // E5S5 bug round 2: mark the run active at acceptance (the
        // extension was told the message was sent) — the session-swap
        // guard sees it before the run starts.
        self.ctx
            .run_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if self
            .ctx
            .msg_tx
            .send(Item::User(crate::agent::QueuedUser {
                text: text.to_string(),
                source: "extension",
                steps: vec![],
                images: vec![],
                compact_summary: DEFAULT_COMPACT_SUMMARY.to_string(),
                custom_trigger: None,
            }))
            .is_err()
        {
            // The agent loop is gone: the turn will never run — don't
            // leave the swap gate stuck.
            self.ctx
                .run_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            crate::corelog::line("[core] core-ext sendMessage dropped — agent loop not running");
        }
    }

    fn append_entry(&self, ext: &str, custom_type: &str, data: &Value) {
        crate::corelog::line(&format!(
            "[core] core-ext {ext} appended a {custom_type} entry"
        ));
        self.ctx
            .session
            .append_entry(json!({"type":"custom","customType":custom_type,"data":data}));
    }

    fn set_session_name(&self, ext: &str, name: &str) {
        crate::corelog::line(&format!(
            "[core] core-ext {ext} set the session name: {name}"
        ));
        self.ctx.session.set_name(Some(name.to_string()));
        if self.ctx.rt.any_subscribed("session_info_changed") {
            self.ctx.rt.fan_out(json!({
                "type":"session_info_changed",
                "event":{"type":"session_info_changed","name":name}
            }));
        }
    }

    fn set_model(&self, _ext: &str, model: &Value) -> bool {
        let (Some(p), Some(m)) = (
            model.get("provider").and_then(Value::as_str),
            model.get("id").and_then(Value::as_str),
        ) else {
            return false;
        };
        match set_model_apply(&self.ctx, p, m) {
            Ok(()) => true,
            Err(e) => {
                crate::corelog::line(&format!("[core] core-ext setModel {p}/{m}: {e}"));
                false
            }
        }
    }

    fn set_thinking_level(&self, _ext: &str, level: &str) {
        set_thinking_level_apply(&self.ctx, Some(level));
    }

    fn execute_tool(&self, _ext: &str, req: &Value) -> Value {
        self.execute_tool_blocking(req)
    }

    fn exec(&self, _ext: &str, req: &Value) -> Value {
        self.exec(req)
    }

    /// The core extension's active tool set (the `set_active_tools` v1
    /// slot — WP-1216 honored it for real): the core filters the model's
    /// tool declarations by the names (`merged_tool_defs`). A
    /// non-array / non-string payload is a host-side protocol error —
    /// logged + ignored (the extension keeps running).
    fn set_active_tools(&self, ext: &str, tools: &Value) {
        let Some(names) = tools.as_array() else {
            crate::corelog::line(&format!(
                "[core] core-ext {ext} set_active_tools: not an array — ignored"
            ));
            return;
        };
        let names: Vec<String> = names
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        crate::corelog::line(&format!(
            "[core] core-ext {ext} set the active tools: {names:?}"
        ));
        *self.ctx.active_tools.lock().unwrap() = Some(names);
    }

    /// The core extension's active tool read (the `get_active_tools`
    /// v2 slot — WP-1216 bug fix): the LIVE active set — the same
    /// source `merged_tool_defs` filters from (built-ins, MCP `direct`
    /// tools, the extensions' model-visible tools, minus any
    /// `set_active_tools` override in flight), so a mid-session snapshot
    /// (e.g. plan-mode's `toolsBeforePlanMode`) captures tools added
    /// after load.
    fn get_active_tools(&self, _ext: &str) -> Option<Vec<String>> {
        Some(active_tool_names(&self.ctx))
    }

    fn ui_response(&self, id: &str, response: &Value) -> bool {
        self.ui_wait
            .lock()
            .unwrap()
            .remove(id)
            .map(|tx| tx.send(response.clone()))
            .is_some()
    }

    /// A core pane's update: the TUI renders it (headless: dropped — the
    /// custom UI is a TUI surface). The first update is the OPEN (the core
    /// vtable has no `pane_open` slot — the host synthesizes it so the TUI
    /// opens the pane before the first `pane_update` fills it).
    fn pane_update(&self, _ext: &str, pane_id: &str, first: bool, desc: &Value) {
        if !self.ctx.tui {
            return;
        }
        if first {
            let mut open = json!({"type":"pane_open","id":pane_id});
            if desc.get("blocked").is_some() {
                open["blocked"] = desc["blocked"].clone();
            }
            let _ = self.ctx.ui_tx.send(open);
        }
        let mut line = json!({"type":"pane_update","id":pane_id});
        for k in ["title", "lines", "list", "input", "blocked"] {
            if let Some(v) = desc.get(k) {
                line[k] = v.clone();
            }
        }
        if self.ctx.ui_tx.send(line).is_err() {
            crate::corelog::line("[core] core-ext pane_update dropped: TUI gone");
        }
    }

    fn pane_close(&self, _ext: &str, pane_id: &str) {
        if !self.ctx.tui {
            return;
        }
        let _ = self
            .ctx
            .ui_tx
            .send(json!({"type":"pane_close","id":pane_id}));
    }
}

#[cfg(test)]
mod tests {
    use super::find_core_ext_dir;
    use std::path::Path;
    /// WP-1210 bug fix 3: a set-but-broken `PI_RUST_CORE_EXT_DIR` (the
    /// silent-empty-registry state is gone): ONE diagnostic, and the
    /// NORMAL discovery still proceeds — from this test's cwd (the repo
    /// root) the cwd-upward walk finds the dev tree's `core-ext/` dir.
    #[tokio::test]
    async fn broken_core_ext_dir_override_logs_and_falls_back() {
        let _guard = crate::corelog::SINK_LOCK.lock().await;
        let tmp =
            std::env::temp_dir().join(format!("pi-rust-coreext-baddir-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let log_path = tmp.join("corelog.txt");
        crate::corelog::set_log_file(&log_path);
        std::env::set_var("PI_RUST_CORE_EXT_DIR", tmp.join("does-not-exist"));
        let dir =
            find_core_ext_dir(Path::new(".")).expect("the normal discovery must still proceed");
        assert_eq!(dir.file_name(), Some(std::ffi::OsStr::new("core-ext")));
        let got = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            got.contains("PI_RUST_CORE_EXT_DIR=") && got.contains("is not a directory"),
            "the broken override must log one diagnostic: {got:?}"
        );
        std::env::remove_var("PI_RUST_CORE_EXT_DIR");
        crate::corelog::reset();
        drop(_guard);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
