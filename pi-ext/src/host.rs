//! The host side of the core-extension ABI (WP-1210,
//! [ADR 0006](../docs/adr/0006-core-extensions-load-in-process-as-so.md)):
//! the `dlopen` host the core drives. [`CoreExtRegistry`] discovers a
//! packed `core-ext/` dir (manifest sha256-verified), `dlopen`s each
//! `libpi-ext-<name>` in name order, builds the [`core::PiCoreApi`]
//! vtable over the host targets the caller implements ([`CoreHost`]),
//! and routes the session to the loaded extensions (decisions, tools,
//! commands, shortcuts, provider streams, panes).
//!
//! This module is the production generalization of the example dlopen
//! host (`examples/pi-ext-core-example/tests/host.rs`). Differences:
//! - **Verification before `dlopen`**: the dir's `manifest.json` (name,
//!   `apiVersion`, sha256 per library) — a missing/unreadable manifest,
//!   an unlisted library, a sha256 mismatch or an `apiVersion` other
//!   than [`core::PI_EXT_CORE_API_VERSION`] is a **refusal** (a
//!   diagnostic; the library is never loaded). A dir without any
//!   `libpi-ext-*` library carries no core extensions (the dev mode:
//!   nothing to load, nothing to verify).
//! - **Fault boundary (the ADR's host half)**: every host→extension call
//!   is wrapped in `catch_unwind`; a [`core::FAULT_MARKER`] error (the
//!   trampoline's in-cdylib catch — the reliable half) or an unwind
//!   (the backstop) marks the extension **faulted**: skipped for the
//!   rest of the session, logged once.
//! - **One active registry per process**: the vtable trampolines reach
//!   the active registry through the process-global slot (the
//!   extension's `user_data` pointer is extension-owned — the host's
//!   state cannot ride along on it). Reinstalling a registry makes a
//!   replaced registry's cdylibs no-op: their `user_data` is unknown to
//!   the new registry (the post-shutdown no-op rule).

use crate::core::{self, PiCoreApi, PiCoreExtCallbacks, FAULT_MARKER, PI_EXT_CORE_API_VERSION};
use crate::core::{read_cstr, to_cstr};
use libloading::{Library, Symbol};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{c_void, CString};
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};

/// The entry symbol every core-extension cdylib exports.
type InitFn = unsafe extern "C" fn(*const PiCoreApi) -> i32;

// =====================================================================
// the host targets (what the vtable trampolines dispatch to)
// =====================================================================

/// The host-implemented vtable targets the root core provides
/// (WP-1210). The registration slots (`register_tool`, `on`,
/// `register_command`, `register_shortcut`, `register_flag`,
/// `register_provider`) are NOT here: the registry records them itself
/// (the host reads them from the registry, architecture order first).
///
/// Every method must be safe to call from any thread (the extension's
/// handler code runs on the calling host thread inside the trampoline,
/// and its own runtime may call a slot from a worker thread) and must
/// not call back into the same extension synchronously (the caller is
/// blocked inside that extension's trampoline).
pub trait CoreHost: Send + Sync {
    /// A load-time MCP forward (`register_mcp_server`): `Ok(())` =
    /// hosted (the vtable returns NULL), `Err(msg)` = the host's typed
    /// error (logged extension-side, never an init failure).
    fn register_mcp_server(&self, ext: &str, name: &str, config: &Value) -> Result<(), String>;
    /// The host's CLI value for `--<name>` (JSON) or `None` (no
    /// occurrence). The default (no occurrences) is the v0 contract:
    /// the core does not parse arbitrary extension flags from argv.
    fn get_flag(&self, _name: &str) -> Option<Value> {
        None
    }
    /// A `ui_request`. Dialog methods (`select`/`confirm`/`input`/
    /// `editor`) are answered here — the host blocks until the answer
    /// or its own timeout (it is the side that blocks) and returns the
    /// `extension_ui_response` JSON; fire-and-forget methods are
    /// rendered/dropped and return `None`.
    fn ui_request(&self, _req: &Value) -> Option<Value> {
        None
    }
    /// The TUI answered a core-ext dialog (the runtime's
    /// `send_ui_response` calls it; no-op hosts have no core-ext dialogs).
    /// The TUI answered a core-ext dialog (the runtime's
    /// `send_ui_response` calls it; no-op hosts have no core-ext dialogs).
    /// `true` = the answer was consumed (a core-ext dialog).
    fn ui_response(&self, _id: &str, _response: &Value) -> bool {
        false
    }
    fn send_user_message(&self, _ext: &str, _msg: &Value) {}
    /// `customType` + data — the core is the source of truth (it fills
    /// id/parentId/timestamp and persists).
    fn append_entry(&self, _ext: &str, _custom_type: &str, _data: &Value) {}
    fn set_session_name(&self, _ext: &str, _name: &str) {}
    /// `true` when the model was switched (the vtable's `1`).
    fn set_model(&self, _ext: &str, _model: &Value) -> bool {
        false
    }
    fn set_thinking_level(&self, _ext: &str, _level: &str) {}
    /// `{ toolCallId, toolName, input }` → the `AgentToolResult` JSON or
    /// `{"error": …}` (the nested `executeTool` round-trip).
    fn execute_tool(&self, _ext: &str, _req: &Value) -> Value {
        json!({"error": "execute_tool is not wired in this host"})
    }
    /// `{ command, args }` → the `ExecResult` JSON.
    fn exec(&self, _ext: &str, _req: &Value) -> Value {
        json!({"error": "exec is not wired in this host"})
    }
    /// The default no-op is for hosts without an active-set mechanism;
    /// the core host implements it (WP-1216: the core filters the
    /// model's tool declarations by the names).
    fn set_active_tools(&self, _ext: &str, _tools: &Value) {}
    /// `get_active_tools` — the host's LIVE active tool names
    /// (WP-1216 bug fix: the port's `pi.getActiveTools` reads the live
    /// set — the v1 load-time seed could not see tools added after
    /// load, e.g. late MCP `direct` tools). `None` = the host has no
    /// live-set mechanism (the vtable returns NULL; the extension keeps
    /// its local mirror — the v1 behavior). The core host returns the
    /// `merged_tool_defs` names (minus any override in flight).
    fn get_active_tools(&self, _ext: &str) -> Option<Vec<String>> {
        None
    }
    /// A core pane update. `first` = the pane's first host call — the
    /// OPEN (the core vtable has no `pane_open` slot; the host opens
    /// lazily on it and tracks that). The descriptor carries the
    /// `custom`-negotiated `blocked` on a fresh open signaled through
    /// `next_key`.
    fn pane_update(&self, _ext: &str, _pane_id: &str, _first: bool, _desc: &Value) {}
    fn pane_close(&self, _ext: &str, _pane_id: &str) {}
    /// A host-side diagnostic line (the fault mark, the collision and
    /// init-unwind lines): the host's LOGGING seam. The core routes it to
    /// its own diagnostic sink (stderr headless, log file in TUI mode);
    /// the default `eprintln!` is for non-TUI hosts — a raw stderr write
    /// mid-session would corrupt the TUI frame.
    fn log(&self, line: &str) {
        eprintln!("{line}");
    }
}

// =====================================================================
// the process-global active registry (the trampolines' back door)
// =====================================================================

/// The active registry of this process. The vtable trampolines are
/// plain `extern "C"` functions — they carry only the extension's
/// `user_data` pointer (extension-owned), so they resolve the registry
/// here. The lock is never held across a host call (clone the `Arc`,
/// drop the lock, then dispatch — a re-entrant vtable call from a
/// nested host callback cannot deadlock).
static ACTIVE: Mutex<Option<Arc<CoreExtRegistry>>> = Mutex::new(None);

/// The active registry, or `None` (no core extensions loaded — the
/// trampoline no-ops).
fn active() -> Option<Arc<CoreExtRegistry>> {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Install (or replace) the active registry. A replaced registry's
/// cdylibs become no-ops (their `user_data` is unknown to the new
/// registry — the post-shutdown no-op rule).
fn install_active(reg: &Arc<CoreExtRegistry>) {
    *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(reg));
}

// =====================================================================
// one loaded extension
// =====================================================================

/// One loaded core extension (one cdylib, one extension per library).
/// The registry owns this; the `user_data` pointer is set by
/// `install_callbacks` during init and identifies the extension in
/// every vtable call.
/// This extension's host vtable + the seed string its `initial_ctx`
/// pointer references. The ABI contract (docs/core-extension-abi.md):
/// the host keeps the vtable valid for the extension's WHOLE lifetime
/// — both are owned by the `CoreExt` the registry holds (process-
/// lifetime), never by a `load` stack frame (a local there dangles
/// when `load` returns — the WP-1213 post-init vtable-call segfault).
struct CoreExtApi {
    /// The seed JSON `api.initial_ctx` points at (its bytes live here
    /// from the `Box::new` and are never moved or reallocated — the
    /// field is read by the CDYLIB through the pointer, never by the
    /// host, so it is "dead" to rustc).
    #[allow(dead_code)]
    seed: CString,
    /// The vtable passed to `pi_ext_core_init_v2`.
    api: PiCoreApi,
}

pub struct CoreExt {
    /// The extension name (the manifest/library file name minus the
    /// `libpi-ext-` prefix).
    pub name: String,
    /// The library file it was `dlopen`ed from (the diagnostic
    /// identity).
    pub path: PathBuf,
    /// Holds the dlopen handle — dropping it would unload the code the
    /// callback table's function pointers live in.
    #[allow(dead_code)]
    lib: Library,
    /// The registry's host (the diagnostic seam — `mark_faulted`'s line
    /// goes through `CoreHost::log`, never raw stderr).
    host: Arc<dyn CoreHost>,
    /// The installed callback table (set during init).
    callbacks: Mutex<Option<PiCoreExtCallbacks>>,
    /// The extension state pointer `install_callbacks` was called with.
    user_data: AtomicPtr<c_void>,
    /// The `on(event)` subscriptions (registration order).
    events: Mutex<Vec<String>>,
    /// The `ready.tools` entries (registration order; a late
    /// `register_tool` with an existing name replaces that entry).
    tools: Mutex<Vec<Value>>,
    /// (name, description?) in registration order.
    commands: Mutex<Vec<(String, Option<String>)>>,
    /// (lowercased key, description?) in registration order.
    shortcuts: Mutex<Vec<(String, Option<String>)>>,
    /// The `ready.flags` entries (registration order).
    flags: Mutex<Vec<Value>>,
    /// Extension-registered provider models keyed `provider/id` (first
    /// registration wins a collision, like the sidecar's registry).
    providers: Mutex<BTreeMap<String, Value>>,
    /// Open core panes (first `pane_update` = open; the host tracks it —
    /// the core vtable has no `pane_open` slot).
    panes: Mutex<std::collections::HashSet<String>>,
    /// The ADR 0006 fault flag (set by the host-side boundary; a
    /// faulted extension is skipped for the rest of the session).
    faulted: AtomicBool,
    /// The one fault line logged (the fault is logged exactly once).
    fault_logged: AtomicBool,
    /// The vtable the extension holds a `&'static` reference to (the
    /// ABI contract, docs/core-extension-abi.md: the host keeps it
    /// valid for the extension's whole lifetime, not just init). Owned
    /// here — with the extension the registry owns (process-lifetime),
    /// never in `load`'s stack frame: a local there would dangle when
    /// `load` returns, and the first post-init vtable call (e.g. a
    /// `session_start` handler's `ui.notify`) would read freed stack
    /// (the WP-1213 segfault that found this).
    api: Box<CoreExtApi>,
}

impl CoreExt {
    fn new(
        name: String,
        path: PathBuf,
        lib: Library,
        host: Arc<dyn CoreHost>,
        api: Box<CoreExtApi>,
    ) -> Self {
        Self {
            name,
            path,
            lib,
            host,
            api,
            callbacks: Mutex::new(None),
            user_data: AtomicPtr::new(std::ptr::null_mut()),
            events: Mutex::new(Vec::new()),
            tools: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
            shortcuts: Mutex::new(Vec::new()),
            flags: Mutex::new(Vec::new()),
            providers: Mutex::new(BTreeMap::new()),
            panes: Mutex::new(std::collections::HashSet::new()),
            faulted: AtomicBool::new(false),
            fault_logged: AtomicBool::new(false),
        }
    }

    fn user_data(&self) -> *mut c_void {
        self.user_data.load(Ordering::Acquire)
    }

    /// The installed callbacks + `user_data`, or `None` when the
    /// extension has not (successfully) finished init.
    fn ready(&self) -> Option<(PiCoreExtCallbacks, *mut c_void)> {
        let cbs = *self
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()?;
        let ud = self.user_data();
        if ud.is_null() {
            return None;
        }
        Some((cbs, ud))
    }

    pub fn subscribed(&self, name: &str) -> bool {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| e == name)
    }

    pub fn is_faulted(&self) -> bool {
        self.faulted.load(Ordering::Acquire)
    }

    /// The ADR 0006 host-side fault marking: set the flag and log the
    /// one line (exactly once, however many call sites observe it).
    fn mark_faulted(&self, what: &str, detail: Option<&str>) {
        self.faulted.store(true, Ordering::Release);
        if self
            .fault_logged
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let detail = detail.map(|d| format!(": {d}")).unwrap_or_default();
        self.host.log(&format!(
            "[pi-ext] core extension {} ({}): faulted ({what}{detail}) — skipped for the rest of the session (the other extensions continue)",
            self.name,
            self.path.display(),
        ));
    }

    /// The host-side fault boundary (the ADR backstop half): run the
    /// cdylib call under `catch_unwind`. An unwind (a foreign exception
    /// the extension's in-cdylib catch missed) marks the extension
    /// faulted; `None` = the call must be treated as skipped.
    fn guard<T>(&self, what: &str, f: impl FnOnce() -> T) -> Option<T> {
        if self.is_faulted() {
            return None;
        }
        match catch_unwind(AssertUnwindSafe(f)) {
            Ok(r) => Some(r),
            Err(payload) => {
                self.mark_faulted(
                    what,
                    Some(&format!(
                        "the call unwound (host backstop): {}",
                        core::panic_message(&*payload)
                    )),
                );
                None
            }
        }
    }

    // ---- the host→extension calls (the callback table) ----

    /// A fire-and-forget fan-out (the subscribed gate is the caller's;
    /// the extension re-checks). The return is discarded.
    pub fn fire(&self, name: &str, payload: &Value) {
        let Some((cbs, ud)) = self.ready() else {
            return;
        };
        let name_c = to_cstr(name);
        let payload_c = to_cstr(&payload.to_string());
        if let Some(r) = self.guard("on_event", || {
            (cbs.on_event)(ud, name_c.as_ptr(), payload_c.as_ptr())
        }) {
            self.fault_check("on_event", r);
        }
    }

    /// A decision answer for a subscribed decision event: `None` when
    /// the extension is not subscribed, is faulted, or the trampoline
    /// answered NULL (no-op); `Some(data)` = the successful answer
    /// (data may be `Value::Null` — a handler that changed nothing).
    pub fn decision(&self, ty: &str, line: &Value) -> Option<Value> {
        if !self.subscribed(ty) {
            return None;
        }
        let (cbs, ud) = self.ready()?;
        let ty_c = to_cstr(ty);
        let line_c = to_cstr(&line.to_string());
        let r = self.guard("on_event", || {
            (cbs.on_event)(ud, ty_c.as_ptr(), line_c.as_ptr())
        })?;
        if r.is_null() {
            return None;
        }
        let s = read_cstr(r);
        if s.contains(FAULT_MARKER) {
            self.mark_faulted("on_event", Some(&s));
            return None;
        }
        serde_json::from_str(&s).ok()
    }

    /// Execute a registered tool → the `AgentToolResult` JSON or
    /// `{"error": …}` (unknown tool / faulted).
    pub fn invoke_tool(&self, name: &str, input: &Value) -> Value {
        let (cbs, ud) = match self.ready() {
            Some(r) => r,
            None => return json!({"error": "extension is faulted or not ready"}),
        };
        let name_c = to_cstr(name);
        let input_c = to_cstr(&input.to_string());
        let Some(r) = self.guard("invoke_tool", || {
            (cbs.invoke_tool)(ud, name_c.as_ptr(), input_c.as_ptr())
        }) else {
            return json!({"error": "extension faulted"});
        };
        let s = read_cstr(r);
        if s.contains(FAULT_MARKER) {
            self.mark_faulted("invoke_tool", Some(&s));
            return json!({"error": s});
        }
        serde_json::from_str(&s)
            .unwrap_or_else(|_| json!({"error": "the tool result is not valid JSON"}))
    }

    /// Execute a registered command → the handler's result JSON
    /// (`Value::Null` when it returned `None`); `Err` = unknown name or
    /// a faulted extension.
    pub fn invoke_command(&self, name: &str, args: &str) -> Result<Value, String> {
        if !self
            .commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(n, _)| n == name)
        {
            return Err(format!("Unknown command: {name}"));
        }
        let (cbs, ud) = self
            .ready()
            .ok_or_else(|| "extension is faulted or not ready".to_string())?;
        let name_c = to_cstr(name);
        let args_c = to_cstr(args);
        let Some(r) = self.guard("invoke_command", || {
            (cbs.invoke_command)(ud, name_c.as_ptr(), args_c.as_ptr())
        }) else {
            return Err("extension faulted".into());
        };
        let s = read_cstr(r);
        if s.contains(FAULT_MARKER) {
            self.mark_faulted("invoke_command", Some(&s));
            return Err(s);
        }
        serde_json::from_str(&s).map_err(|_| "the command result is not valid JSON".to_string())
    }

    /// Dispatch a registered shortcut (case-insensitive key); `Ok(())`
    /// = handled, `Err` = no shortcut owns the key (or faulted).
    pub fn invoke_shortcut(&self, key: &str) -> Result<(), String> {
        let key_l = key.to_lowercase();
        let (cbs, ud) = self
            .ready()
            .ok_or_else(|| "extension is faulted or not ready".to_string())?;
        let key_c = to_cstr(&key_l);
        let r = self.guard("invoke_shortcut", || {
            (cbs.invoke_shortcut)(ud, key_c.as_ptr())
        });
        match r {
            None => Err("extension faulted".into()),
            Some(p) if p.is_null() => Ok(()),
            Some(p) => {
                let s = read_cstr(p);
                if s.contains(FAULT_MARKER) {
                    self.mark_faulted("invoke_shortcut", Some(&s));
                }
                serde_json::from_str::<Value>(&s)
                    .ok()
                    .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                    .map_or_else(|| Ok(()), Err)
            }
        }
    }

    // ---- provider streams (the provider-plugin-ABI poll shape) ----

    /// Start a provider stream → the (possibly extension-assigned)
    /// stream id; `Err` = unknown provider/model or a faulted
    /// extension.
    pub fn stream_open(
        &self,
        stream_id: &str,
        model: &Value,
        messages: &Value,
        options: &Value,
    ) -> Result<String, String> {
        let (cbs, ud) = self
            .ready()
            .ok_or_else(|| "extension is faulted or not ready".to_string())?;
        let req = json!({ "streamId": stream_id, "model": model, "messages": messages, "options": options });
        let req_c = to_cstr(&req.to_string());
        let Some(r) = self.guard("provider_stream_open", || {
            (cbs.provider_stream_open)(ud, req_c.as_ptr())
        }) else {
            return Err("extension faulted".into());
        };
        let s = read_cstr(r);
        if s.contains(FAULT_MARKER) {
            self.mark_faulted("provider_stream_open", Some(&s));
            return Err(s);
        }
        let v: Value = serde_json::from_str(&s).unwrap_or(Value::Null);
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            return Err(e.to_string());
        }
        Ok(v.get("streamId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| stream_id.to_string()))
    }

    /// The next stream event (blocking per event); `None` once the
    /// stream has ended (or the extension is faulted / the stream is
    /// unknown).
    pub fn stream_next(&self, stream_id: &str) -> Option<Value> {
        let (cbs, ud) = self.ready()?;
        let id_c = to_cstr(stream_id);
        let r = self.guard("provider_stream_next", || {
            (cbs.provider_stream_next)(ud, id_c.as_ptr())
        })?;
        if r.is_null() {
            return None;
        }
        let s = read_cstr(r);
        if s.contains(FAULT_MARKER) {
            self.mark_faulted("provider_stream_next", Some(&s));
            return None;
        }
        serde_json::from_str(&s).ok()
    }

    /// Free the stream state (idempotent).
    pub fn stream_close(&self, stream_id: &str) {
        if let Some((cbs, ud)) = self.ready() {
            let id_c = to_cstr(stream_id);
            let _ = self.guard("provider_stream_close", || {
                (cbs.provider_stream_close)(ud, id_c.as_ptr())
            });
        }
    }

    // ---- panes ----

    /// Record a `pane_update` (the extension→host vtable call): returns
    /// `true` when this was the pane's FIRST update (the open — the
    /// core vtable has no `pane_open` slot).
    pub fn pane_updated(&self, pane_id: &str) -> bool {
        self.panes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pane_id.to_string())
    }

    pub fn pane_closed(&self, pane_id: &str) {
        self.panes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pane_id);
    }

    pub fn has_pane(&self, pane_id: &str) -> bool {
        self.panes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(pane_id)
    }

    /// A TUI key for an open pane (`PaneKeyInput` JSON).
    pub fn on_pane_key(&self, pane_id: &str, key: &Value) {
        if !self.has_pane(pane_id) {
            return;
        }
        let Some((cbs, ud)) = self.ready() else {
            return;
        };
        let id_c = to_cstr(pane_id);
        let key_c = to_cstr(&key.to_string());
        let _ = self.guard("on_pane_key", || {
            (cbs.on_pane_key)(ud, id_c.as_ptr(), key_c.as_ptr())
        });
    }

    // ---- shutdown (the ABI's step 5 + 6) ----

    /// Clean shutdown: the `session_shutdown` event first (that is what
    /// runs the extension's `session_shutdown` handlers — only if it
    /// subscribed), then the `shutdown` callback (best-effort,
    /// idempotent; it runs even for a faulted extension).
    pub fn shutdown(&self) {
        if self.subscribed("session_shutdown") {
            self.fire(
                "session_shutdown",
                &json!({ "event": { "type": "session_shutdown", "reason": "quit" } }),
            );
        }
        if let Some((cbs, ud)) = self.ready() {
            let _ = catch_unwind(AssertUnwindSafe(|| (cbs.shutdown)(ud)));
        }
    }

    // ---- the registry reads ----

    /// The extension's ACTIVE tools (upstream activation rule:
    /// `direct`/`model-only` exposure activate on registration unless
    /// `defaultActive` is false; `codemode`/`deferred` do not). The
    /// core's `set_active_tools` override (WP-1216) does NOT flow into
    /// this read — it filters the core's merged model tool
    /// declarations (`merged_tool_defs`), not this registry read).
    pub fn active_tools(&self) -> Vec<Value> {
        self.tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|t| {
                if t.get("defaultActive") == Some(&json!(false)) {
                    return false;
                }
                matches!(
                    t.get("exposure").and_then(Value::as_str),
                    None | Some("direct") | Some("model-only")
                )
            })
            .cloned()
            .collect()
    }

    pub fn all_tools(&self) -> Vec<Value> {
        self.tools.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.all_tools()
            .iter()
            .any(|t| t.get("name").and_then(Value::as_str) == Some(name))
    }

    pub fn commands(&self) -> Vec<(String, Option<String>)> {
        self.commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn shortcuts(&self) -> Vec<(String, Option<String>)> {
        self.shortcuts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn flags(&self) -> Vec<Value> {
        self.flags.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn provider_models(&self) -> BTreeMap<String, Value> {
        self.providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    // ---- the vtable registration landings (called by the trampolines) ----

    fn reg_tool(&self, tool: &Value) {
        let mut tools = self.tools.lock().unwrap_or_else(|e| e.into_inner());
        let name = tool.get("name").and_then(Value::as_str);
        if let Some(name) = name {
            if let Some(i) = tools
                .iter()
                .position(|t| t.get("name").and_then(Value::as_str) == Some(name))
            {
                tools[i] = tool.clone(); // a late re-registration replaces
                return;
            }
        }
        tools.push(tool.clone());
    }

    fn reg_event(&self, event: &str) {
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if !events.iter().any(|e| e == event) {
            events.push(event.to_string());
        }
    }

    fn reg_command(&self, payload: &Value) {
        let Some(name) = payload.get("name").and_then(Value::as_str) else {
            return;
        };
        let description = payload
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut commands = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        if !commands.iter().any(|(n, _)| n == name) {
            commands.push((name.to_string(), description));
        }
    }

    fn reg_shortcut(&self, payload: &Value) {
        let Some(key) = payload.get("key").and_then(Value::as_str) else {
            return;
        };
        let description = payload
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);
        let key = key.to_lowercase();
        let mut shortcuts = self.shortcuts.lock().unwrap_or_else(|e| e.into_inner());
        if !shortcuts.iter().any(|(k, _)| k == &key) {
            shortcuts.push((key, description));
        }
    }

    fn reg_flag(&self, flag: &Value) {
        let name = flag.get("name").and_then(Value::as_str);
        let mut flags = self.flags.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(name) = name {
            if flags
                .iter()
                .any(|f| f.get("name").and_then(Value::as_str) == Some(name))
            {
                return;
            }
        }
        flags.push(flag.clone());
    }

    fn reg_provider(&self, payload: &Value) {
        // The `ready.providers` entry shape: { name, models:
        // [{ provider, id, api?, name? }] } — keyed `provider/id`,
        // first registration wins (the sidecar's registry rule).
        let Some(models) = payload.get("models").and_then(Value::as_array) else {
            return;
        };
        let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
        let mut providers = self.providers.lock().unwrap_or_else(|e| e.into_inner());
        for m in models {
            let Some(id) = m.get("id").and_then(Value::as_str) else {
                continue;
            };
            let provider = m.get("provider").and_then(Value::as_str).unwrap_or(name);
            let mut model = m.clone();
            model["provider"] = Value::String(provider.to_string());
            providers.entry(format!("{provider}/{id}")).or_insert(model);
        }
    }

    /// A faulted extension's string return carries the
    /// [`FAULT_MARKER`] — mark it (the one-line rule).
    fn fault_check(&self, what: &str, r: *const u8) {
        if r.is_null() {
            return;
        }
        let s = read_cstr(r);
        if s.contains(FAULT_MARKER) {
            self.mark_faulted(what, Some(&s));
        }
    }
}

// =====================================================================
// the registry (the loader + the session router)
// =====================================================================

/// The in-process core-extension set (WP-1210, ADR 0006): the loaded
/// cdylibs + their registries (tools/commands/flags/events/providers),
/// in name order — the FIRST architecture-order slot (before the
/// sidecar and the user peers).
pub struct CoreExtRegistry {
    /// The host (an `Arc` — every loaded extension holds a clone so the
    /// diagnostics seam (`CoreHost::log`) is reachable from
    /// `mark_faulted` without a registry back-pointer).
    host: Arc<dyn CoreHost>,
    exts: Mutex<Vec<Arc<CoreExt>>>,
    /// The extension whose init is running (the registration vtable
    /// calls land through this slot: they carry the extension's
    /// `user_data`, which is only known after `install_callbacks` —
    /// i.e. usually AFTER the registrations).
    initing: Mutex<Option<Arc<CoreExt>>>,
}

impl CoreExtRegistry {
    /// The extension currently in init (the registration-slot fallback).
    fn initing(&self) -> Option<Arc<CoreExt>> {
        self.initing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// An empty registry (no core-ext dir, or nothing loadable in it).
    /// The host is retained so a future install is possible; nothing is
    /// ever loaded. Does NOT install into the process-global vtable slot:
    /// an empty registry resolves nothing (`ext_for` finds neither an
    /// extension nor an initing one), exactly like an unset slot — and
    /// installing here would clobber a CONCURRENT `load`'s slot mid-init
    /// (its registrations would resolve against this empty registry and
    /// be dropped — the WP-1210 test race; a production `placeholder`
    /// swap must never race the startup `load` either).
    pub fn empty(host: Box<dyn CoreHost>) -> Arc<Self> {
        Arc::new(Self {
            host: host.into(),
            exts: Mutex::new(Vec::new()),
            initing: Mutex::new(None),
        })
    }

    /// Load the packed `core-ext/` dir at `dir` (manifest-verified,
    /// `dlopen` in name order). `seed` = the `initial_ctx` context seed
    /// (JSON, the ABI's `{ mode, hasUi?, cwd?, sessionName?, model?,
    /// thinkingLevel?, paneTimeoutMs? }`).
    ///
    /// Returns the registry + the startup report lines (loaded /
    /// refused / skipped — the core logs each; none is fatal).
    pub fn load(dir: &Path, host: Box<dyn CoreHost>, seed: &Value) -> (Arc<Self>, Vec<String>) {
        let host: Arc<dyn CoreHost> = host.into();
        let reg = Arc::new(Self {
            host: Arc::clone(&host),
            exts: Mutex::new(Vec::new()),
            initing: Mutex::new(None),
        });
        let mut report: Vec<String> = Vec::new();
        // The platform library extension (the packed layout:
        // `libpi-ext-<name>.{so,dylib,dll}` — the `lib` prefix on every
        // platform, including Windows).
        let lib_ext = if cfg!(windows) {
            "dll"
        } else if cfg!(target_os = "macos") {
            "dylib"
        } else {
            "so"
        };
        let libs = list_core_ext_libs(dir, lib_ext);
        if libs.is_empty() {
            install_active(&reg);
            return (reg, report);
        }
        // The manifest gates every library: without it nothing is
        // verifiable, so nothing loads.
        let manifest_path = dir.join("manifest.json");
        let manifest: Manifest = match fs::read_to_string(&manifest_path) {
            Err(e) => {
                let word = if libs.len() == 1 { "y" } else { "ies" };
                report.push(format!(
                    "core-ext manifest {} unreadable: {e} — all {} librar{word} refused",
                    manifest_path.display(),
                    libs.len()
                ));
                install_active(&reg);
                return (reg, report);
            }
            Ok(raw) => match serde_json::from_str::<Manifest>(&raw) {
                Ok(m) => m,
                Err(e) => {
                    let word = if libs.len() == 1 { "y" } else { "ies" };
                    report.push(format!(
                        "core-ext manifest {} invalid: {e} — all {} librar{word} refused",
                        manifest_path.display(),
                        libs.len()
                    ));
                    install_active(&reg);
                    return (reg, report);
                }
            },
        };
        // The trampolines must resolve the registry DURING init (the
        // init-time vtable calls land through it).
        install_active(&reg);
        for (name, path) in libs {
            match manifest.extensions.iter().find(|e| e.name == name) {
                None => {
                    report.push(format!(
                        "core extension {name} ({}): not in the manifest — refused",
                        path.display()
                    ));
                    continue;
                }
                Some(e) => {
                    if e.api_version != PI_EXT_CORE_API_VERSION {
                        report.push(format!(
                            "core extension {name} ({}): manifest apiVersion {} != {PI_EXT_CORE_API_VERSION} — refused",
                            path.display(),
                            e.api_version
                        ));
                        continue;
                    }
                    match sha256_hex(&path) {
                        None => {
                            report.push(format!(
                                "core extension {name} ({}): unreadable — refused",
                                path.display()
                            ));
                            continue;
                        }
                        Some(h) => {
                            if !h.eq_ignore_ascii_case(e.sha256.trim()) {
                                report.push(format!(
                                    "core extension {name} ({}): sha256 mismatch (manifest {}) — refused",
                                    path.display(),
                                    e.sha256
                                ));
                                continue;
                            }
                        }
                    }
                }
            }
            // dlopen (a failure is a skip; the run continues).
            let lib = match unsafe { Library::new(&path) } {
                Ok(l) => l,
                Err(e) => {
                    report.push(format!(
                        "core extension {name} ({}): dlopen failed: {e} — skipped",
                        path.display()
                    ));
                    continue;
                }
            };
            let entry: Symbol<InitFn> = match unsafe { lib.get(core::ENTRY_SYMBOL.as_bytes()) } {
                Ok(s) => s,
                Err(e) => {
                    report.push(format!(
                        "core extension {name} ({}): entry symbol `{}` missing: {e} — skipped",
                        path.display(),
                        core::ENTRY_SYMBOL
                    ));
                    continue;
                }
            };
            let entry = *entry;
            // The vtable the cdylib holds a `&'static` reference to —
            // built BEFORE the extension and stored in it (the registry
            // keeps it alive for the whole session; a stack local in
            // `load` would dangle after `load` returns — the WP-1213
            // post-init vtable-call segfault).
            let api = Box::new({
                // The seed string `initial_ctx` points at — it lives in
                // the box with the vtable (the pointer is computed
                // before the move; the bytes are never moved again).
                // `as_bytes_with_nul().as_ptr()` (NOT `CString::as_ptr()`
                // — its `c_char` is i8 on x86_64 + macOS, u8 on aarch64
                // + Windows, so the vtable's `*const u8` field would
                // not type-check on every target): the same bytes,
                // incl. the NUL terminator, typed as `*const u8` on
                // all of them.
                let seed = CString::new(seed.to_string())
                    .unwrap_or_else(|_| CString::new(String::new()).unwrap());
                let seed_ptr = seed.as_bytes_with_nul().as_ptr();
                CoreExtApi {
                    seed,
                    api: PiCoreApi {
                        abi_version: PI_EXT_CORE_API_VERSION,
                        initial_ctx: seed_ptr,
                        register_tool: v_register_tool,
                        on: v_on,
                        register_command: v_register_command,
                        register_shortcut: v_register_shortcut,
                        register_flag: v_register_flag,
                        register_provider: v_register_provider,
                        register_mcp_server: v_register_mcp_server,
                        install_callbacks: v_install_callbacks,
                        get_flag: v_get_flag,
                        ui_request: v_ui_request,
                        send_user_message: v_send_user_message,
                        append_entry: v_append_entry,
                        set_session_name: v_set_session_name,
                        set_model: v_set_model,
                        set_thinking_level: v_set_thinking_level,
                        execute_tool: v_execute_tool,
                        exec: v_exec,
                        set_active_tools: v_set_active_tools,
                        pane_update: v_pane_update,
                        pane_close: v_pane_close,
                        get_active_tools: v_get_active_tools,
                    },
                }
            });
            // Register the extension BEFORE init: the init-time vtable
            // calls (registration, install_callbacks) resolve through
            // the registry by `user_data`. A failed init is popped —
            // anything registered during it is discarded.
            let ext = Arc::new(CoreExt::new(
                name.clone(),
                path.clone(),
                lib,
                Arc::clone(&host),
                api,
            ));
            {
                reg.exts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(Arc::clone(&ext));
            }
            let api = &ext.api.api;
            // The registration-slot window: open before the entry
            // call, close after it (a failed init registers nothing).
            *reg.initing.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&ext));
            // The host-side backstop: a panic that escapes the cdylib's
            // own catch (a foreign exception) must not take the core
            // down.
            let rc = catch_unwind(AssertUnwindSafe(|| unsafe { entry(api) })).unwrap_or_else(
                |payload| {
                    reg.host.log(&format!(
                        "[pi-ext] core extension {name}: init unwound into the host: {} — skipped",
                        core::panic_message(&*payload)
                    ));
                    1
                },
            );
            *reg.initing.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if rc != 0 {
                reg.exts.lock().unwrap_or_else(|e| e.into_inner()).pop();
                report.push(format!(
                    "core extension {name} ({}): init failed (rc {rc}) — skipped (the session continues)",
                    path.display()
                ));
            } else {
                let tools = ext.all_tools().len();
                report.push(format!(
                    "core extension {name} loaded: {tools} tool(s) from {}",
                    path.display()
                ));
            }
        }
        (reg, report)
    }

    /// The loaded extensions (name order — the architecture order).
    pub fn extensions(&self) -> Vec<Arc<CoreExt>> {
        self.exts.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_empty(&self) -> bool {
        self.extensions().is_empty()
    }

    /// Any loaded extension subscribed `name` (the send gate; a faulted
    /// extension's own calls are skipped — same as a degraded peer).
    pub fn any_subscribed(&self, name: &str) -> bool {
        self.extensions().iter().any(|e| e.subscribed(name))
    }

    /// Fire-and-forget fan-out to the subscribed extensions (name
    /// order).
    pub fn fire_forget(&self, name: &str, line: &Value) {
        for ext in self.extensions() {
            if ext.subscribed(name) {
                ext.fire(name, line);
            }
        }
    }

    /// The in-core slot's decision answer for ONE extension — the
    /// bridge runtime iterates the extensions individually (each is its
    /// own architecture-order slot, so input/convo/text threading and
    /// first-block-wins are the shared peer logic).
    pub fn decision(&self, ext: &CoreExt, ty: &str, line: &Value) -> Option<Value> {
        ext.decision(ty, line)
    }

    /// The first (architecture-order) extension owning `name` — `None`
    /// when none owns it (a faulted extension does not own its tools:
    /// its calls are refused for the rest of the session).
    pub fn tool_owner(&self, name: &str) -> Option<Arc<CoreExt>> {
        self.extensions()
            .into_iter()
            .find(|e| !e.is_faulted() && e.has_tool(name))
    }

    /// `name` was registered by ANY loaded extension (healthy or
    /// faulted — the "was in the model's tool set, now dropped" check).
    pub fn known_tool(&self, name: &str) -> bool {
        self.extensions().iter().any(|e| e.has_tool(name))
    }

    /// The aggregated core tools (architecture order: the registry's
    /// name order; the bridge merges the peers after these).
    pub fn tools(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for e in self.extensions() {
            out.extend(e.all_tools());
        }
        out
    }

    /// The ACTIVE tools of the non-faulted extensions (architecture
    /// order — the bridge merges these FIRST, before the peers). A
    /// faulted extension's tools are dropped for the rest of the session.
    pub fn active_tools(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for e in self.extensions() {
            if e.is_faulted() {
                continue;
            }
            out.extend(e.active_tools());
        }
        out
    }

    /// The first (architecture-order) non-faulted extension owning the
    /// command `name`.
    pub fn command_owner(&self, name: &str) -> Option<Arc<CoreExt>> {
        self.extensions()
            .into_iter()
            .find(|e| !e.is_faulted() && e.commands().iter().any(|(n, _)| n == name))
    }

    /// The first (architecture-order) non-faulted extension owning the
    /// shortcut `key` (case-insensitive).
    pub fn shortcut_owner(&self, key: &str) -> Option<Arc<CoreExt>> {
        let key = key.to_lowercase();
        self.extensions()
            .into_iter()
            .find(|e| !e.is_faulted() && e.shortcuts().iter().any(|(k, _)| k == &key))
    }

    /// The first (architecture-order) non-faulted extension owning the
    /// provider model `provider/id`.
    pub fn model_owner(&self, model: &Value) -> Option<Arc<CoreExt>> {
        let p = model.get("provider").and_then(Value::as_str).unwrap_or("");
        let id = model.get("id").and_then(Value::as_str).unwrap_or("");
        let key = format!("{p}/{id}");
        self.extensions()
            .into_iter()
            .find(|e| !e.is_faulted() && e.provider_models().contains_key(&key))
    }

    /// The aggregated extension-registered provider models
    /// (`provider/id` → model; first source wins a collision).
    pub fn ext_models(&self) -> BTreeMap<String, Value> {
        let mut out: BTreeMap<String, Value> = BTreeMap::new();
        for e in self.extensions() {
            for (k, v) in e.provider_models() {
                out.entry(k).or_insert(v);
            }
        }
        out
    }

    /// The aggregated extension-registered flags (architecture order;
    /// the first source wins a name collision — the tool-collision
    /// rule's direction).
    pub fn flags(&self) -> Vec<Value> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for e in self.extensions() {
            for f in e.flags() {
                let Some(name) = f.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !seen.insert(name.to_string()) {
                    self.host.log(&format!(
                        "[pi-ext] core flag collision: '{name}' from an earlier extension is kept; the later one is dropped"
                    ));
                    continue;
                }
                out.push(f);
            }
        }
        out
    }

    /// The aggregated extension-registered commands (name, description)
    /// in name order (the WP-1210 load order), skipping FAULTED
    /// extensions — what the TUI lists must be what `command_owner` would
    /// dispatch (a faulted extension refuses every further call, ADR
    /// 0006). A name collision: the EARLIER extension wins, the later one
    /// is dropped + logged once (the tool-collision rule's direction, the
    /// `flags` pattern).
    pub fn commands(&self) -> Vec<(String, Option<String>)> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for e in self.extensions() {
            if e.is_faulted() {
                continue;
            }
            for (name, description) in e.commands() {
                if !seen.insert(name.clone()) {
                    self.host.log(&format!(
                        "[pi-ext] core command collision: '{name}' from an earlier extension is kept; the later one is dropped"
                    ));
                    continue;
                }
                out.push((name, description));
            }
        }
        out
    }

    /// The aggregated extension-registered shortcuts (lowercased key,
    /// description) in name order, with the same FAULTED-skip and
    /// earlier-wins collision rules as `commands` (a faulted extension's
    /// keys would not dispatch — `shortcut_owner` skips it).
    pub fn shortcuts(&self) -> Vec<(String, Option<String>)> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for e in self.extensions() {
            if e.is_faulted() {
                continue;
            }
            for (key, description) in e.shortcuts() {
                if !seen.insert(key.clone()) {
                    self.host.log(&format!(
                        "[pi-ext] core shortcut collision: '{key}' from an earlier extension is kept; the later one is dropped"
                    ));
                    continue;
                }
                out.push((key, description));
            }
        }
        out
    }

    /// The extension that owns the open core pane `pane_id`.
    pub fn pane_owner(&self, pane_id: &str) -> Option<Arc<CoreExt>> {
        self.extensions()
            .into_iter()
            .find(|e| !e.is_faulted() && e.has_pane(pane_id))
    }

    /// Clean shutdown of every loaded extension (the ABI's step 5 + 6,
    /// name order).
    pub fn shutdown(&self) {
        for e in self.extensions() {
            e.shutdown();
        }
    }

    /// The host target (the vtable trampolines dispatch through it).
    pub fn host(&self) -> &dyn CoreHost {
        self.host.as_ref()
    }
}

// =====================================================================
// the manifest + the packed layout
// =====================================================================

/// The packed `core-ext/manifest.json` (the payload's identity): one
/// entry per library — name, the ABI version it was built for, the
/// library file's sha256 (lowercase hex).
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    extensions: Vec<ManifestEntry>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestEntry {
    name: String,
    #[serde(rename = "apiVersion")]
    api_version: u32,
    #[serde(rename = "sha256")]
    sha256: String,
}

/// The `libpi-ext-<name>.<lib_ext>` files in `dir`, as (name, path) in
/// NAME order (the WP-1210 load order). A dir without any is `None`-
/// equivalent (an empty vec — no core extensions, the dev mode).
fn list_core_ext_libs(dir: &Path, lib_ext: &str) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return out;
    };
    let prefix = "libpi-ext-";
    for e in rd.flatten() {
        let p = e.path();
        let Some(fname) = p.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !p.is_file() || !fname.starts_with(prefix) || !fname.ends_with(&format!(".{lib_ext}")) {
            continue;
        }
        let name = fname[prefix.len()..fname.len() - lib_ext.len() - 1].to_string();
        if !name.is_empty() {
            out.push((name, p));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The file's sha256 (lowercase hex), or `None` when unreadable.
fn sha256_hex(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let digest = Sha256::digest(bytes);
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

// =====================================================================
// the host vtable (the extern "C" trampolines)
// =====================================================================
//
// Each trampoline: resolve the active registry → resolve the extension
// by `user_data` (a stale/unknown pointer is the post-shutdown case —
// no-op) → dispatch. The host target is called with the lock dropped
// (`active()` clones the `Arc` and releases the slot).

/// The extension for a vtable `user_data` (the post-shutdown /
/// stale-pointer case resolves to `None` — no-op), falling back to the
/// extension currently in init (the registration calls: their
/// `user_data` is not known to the host yet — see `initing`).
fn ext_for(reg: &CoreExtRegistry, ud: *mut c_void) -> Option<Arc<CoreExt>> {
    let by_ptr = (!ud.is_null())
        .then(|| reg.extensions().into_iter().find(|e| e.user_data() == ud))
        .flatten();
    by_ptr.or_else(|| reg.initing())
}

extern "C" fn v_register_tool(ud: *mut c_void, payload: *const u8) {
    let Some(reg) = active() else { return };
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return;
    };
    if let Some(ext) = ext_for(&reg, ud) {
        ext.reg_tool(&v);
    }
}

extern "C" fn v_on(ud: *mut c_void, name: *const u8) {
    let Some(reg) = active() else { return };
    let n = read_cstr(name);
    if let Some(ext) = ext_for(&reg, ud) {
        ext.reg_event(&n);
    }
}

extern "C" fn v_register_command(ud: *mut c_void, payload: *const u8) {
    let Some(reg) = active() else { return };
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return;
    };
    if let Some(ext) = ext_for(&reg, ud) {
        ext.reg_command(&v);
    }
}

extern "C" fn v_register_shortcut(ud: *mut c_void, payload: *const u8) {
    let Some(reg) = active() else { return };
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return;
    };
    if let Some(ext) = ext_for(&reg, ud) {
        ext.reg_shortcut(&v);
    }
}

extern "C" fn v_register_flag(ud: *mut c_void, payload: *const u8) {
    let Some(reg) = active() else { return };
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return;
    };
    if let Some(ext) = ext_for(&reg, ud) {
        ext.reg_flag(&v);
    }
}

extern "C" fn v_register_provider(ud: *mut c_void, payload: *const u8) {
    let Some(reg) = active() else { return };
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return;
    };
    if let Some(ext) = ext_for(&reg, ud) {
        ext.reg_provider(&v);
    }
}

extern "C" fn v_register_mcp_server(
    ud: *mut c_void,
    name: *const u8,
    config: *const u8,
) -> *const u8 {
    let Some(reg) = active() else {
        return out_null();
    };
    let ext = match ext_for(&reg, ud) {
        Some(e) => e,
        None => return out_null(),
    };
    let name_s = read_cstr(name);
    let Ok(cfg) = serde_json::from_str::<Value>(&read_cstr(config)) else {
        return out_err("register_mcp_server: the config is not valid JSON");
    };
    // The host's typed error string (NULL = hosted) — the extension
    // logs it; it is never an init failure.
    match reg.host().register_mcp_server(&ext.name, &name_s, &cfg) {
        Ok(()) => out_null(),
        Err(msg) => out_err(&msg),
    }
}

extern "C" fn v_install_callbacks(ud: *mut c_void, cbs: *const PiCoreExtCallbacks) {
    let Some(reg) = active() else { return };
    let Some(ext) = ext_for(&reg, ud) else { return };
    // SAFETY: the extension keeps the table valid for its lifetime (a
    // static in the cdylib) — the same contract the example host relies
    // on.
    let cbs = unsafe { &*cbs };
    *ext.callbacks.lock().unwrap_or_else(|e| e.into_inner()) = Some(*cbs);
    ext.user_data.store(ud, Ordering::Release);
}

extern "C" fn v_get_flag(ud: *mut c_void, name: *const u8) -> *const u8 {
    let Some(reg) = active() else {
        return out_null();
    };
    if ext_for(&reg, ud).is_none() {
        return out_null();
    }
    match reg.host().get_flag(&read_cstr(name)) {
        Some(v) => out(&v.to_string()),
        None => out_null(),
    }
}

extern "C" fn v_ui_request(ud: *mut c_void, payload: *const u8) -> *const u8 {
    let Some(reg) = active() else {
        return out_null();
    };
    if ext_for(&reg, ud).is_none() {
        return out_null();
    }
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return out_null();
    };
    match reg.host().ui_request(&v) {
        Some(r) => out(&r.to_string()),
        None => out_null(),
    }
}

extern "C" fn v_send_user_message(ud: *mut c_void, payload: *const u8) {
    let Some(reg) = active() else { return };
    let Some(ext) = ext_for(&reg, ud) else { return };
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return;
    };
    reg.host().send_user_message(&ext.name, &v);
}

extern "C" fn v_append_entry(ud: *mut c_void, custom_type: *const u8, data: *const u8) {
    let Some(reg) = active() else { return };
    let Some(ext) = ext_for(&reg, ud) else { return };
    let Ok(d) = serde_json::from_str::<Value>(&read_cstr(data)) else {
        return;
    };
    reg.host()
        .append_entry(&ext.name, &read_cstr(custom_type), &d);
}

extern "C" fn v_set_session_name(ud: *mut c_void, name: *const u8) {
    let Some(reg) = active() else { return };
    let Some(ext) = ext_for(&reg, ud) else { return };
    reg.host().set_session_name(&ext.name, &read_cstr(name));
}

extern "C" fn v_set_model(ud: *mut c_void, payload: *const u8) -> i32 {
    let Some(reg) = active() else { return 0 };
    let Some(ext) = ext_for(&reg, ud) else {
        return 0;
    };
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return 0;
    };
    i32::from(reg.host().set_model(&ext.name, &v))
}

extern "C" fn v_set_thinking_level(ud: *mut c_void, level: *const u8) {
    let Some(reg) = active() else { return };
    let Some(ext) = ext_for(&reg, ud) else { return };
    reg.host().set_thinking_level(&ext.name, &read_cstr(level));
}

extern "C" fn v_execute_tool(ud: *mut c_void, payload: *const u8) -> *const u8 {
    let Some(reg) = active() else {
        return out_err("no active core extension registry");
    };
    let Some(ext) = ext_for(&reg, ud) else {
        return out_err("extension state gone");
    };
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return out_err("execute_tool: the request is not valid JSON");
    };
    out(&reg.host().execute_tool(&ext.name, &v).to_string())
}

extern "C" fn v_exec(ud: *mut c_void, payload: *const u8) -> *const u8 {
    let Some(reg) = active() else {
        return out_err("no active core extension registry");
    };
    let Some(ext) = ext_for(&reg, ud) else {
        return out_err("extension state gone");
    };
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return out_err("exec: the request is not valid JSON");
    };
    out(&reg.host().exec(&ext.name, &v).to_string())
}

extern "C" fn v_set_active_tools(ud: *mut c_void, payload: *const u8) {
    let Some(reg) = active() else { return };
    let Some(ext) = ext_for(&reg, ud) else { return };
    // The host's active-set hook (WP-1216: the core filters the
    // model's tool declarations by the names; hosts without an
    // active-set mechanism use the default no-op).
    let Ok(v) = serde_json::from_str::<Value>(&read_cstr(payload)) else {
        return;
    };
    reg.host().set_active_tools(&ext.name, &v);
}

extern "C" fn v_get_active_tools(ud: *mut c_void) -> *const u8 {
    let Some(reg) = active() else {
        return out_null();
    };
    let Some(ext) = ext_for(&reg, ud) else {
        return out_null();
    };
    // The host's LIVE active set (WP-1216 bug fix); `None` = no
    // live-set mechanism (NULL → the extension keeps its local mirror).
    match reg.host().get_active_tools(&ext.name) {
        Some(names) => out(&serde_json::to_string(&names).unwrap_or_else(|_| "[]".into())),
        None => out_null(),
    }
}

extern "C" fn v_pane_update(ud: *mut c_void, pane_id: *const u8, desc: *const u8) {
    let Some(reg) = active() else { return };
    let Some(ext) = ext_for(&reg, ud) else { return };
    let id = read_cstr(pane_id);
    let first = ext.pane_updated(&id);
    let Ok(d) = serde_json::from_str::<Value>(&read_cstr(desc)) else {
        return;
    };
    reg.host().pane_update(&ext.name, &id, first, &d);
}

extern "C" fn v_pane_close(ud: *mut c_void, pane_id: *const u8) {
    let Some(reg) = active() else { return };
    let Some(ext) = ext_for(&reg, ud) else { return };
    let id = read_cstr(pane_id);
    ext.pane_closed(&id);
    reg.host().pane_close(&ext.name, &id);
}

// The trampoline's string returns: the provider-plugin-ABI ownership
// convention (valid until the next callback on the same thread — the
// extension copies before its next call). The per-thread buffer is the
// same shape as `core`'s `OUT_BUF` (host side).
thread_local! {
    static HOST_OUT_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn out(s: &str) -> *const u8 {
    HOST_OUT_BUF.with(|b| {
        let mut b = b.borrow_mut();
        b.clear();
        b.extend_from_slice(s.as_bytes());
        b.push(0);
        b.as_ptr()
    })
}

fn out_null() -> *const u8 {
    std::ptr::null()
}

fn out_err(e: &str) -> *const u8 {
    out(&format!("{{\"error\":{}}}", json!(e)))
}

#[cfg(test)]
mod tests {
    //! The host-side loader's unit surface, against a dependency-free
    //! cdylib stub (rustc-compiled, the provider-plugin-test pattern —
    //! the stub speaks the raw ABI, so the tests pin the loader's
    //! verification + dispatch without pulling in a port crate).

    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    static DIR_CTR: AtomicU64 = AtomicU64::new(0);

    /// Serialize the in-process registry installs: the process-global
    /// ACTIVE slot is one per process, so load-execute cycles run
    /// sequentially.
    static LOAD_LOCK: Mutex<()> = Mutex::new(());

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-ext-host-{tag}-{}-{}",
            std::process::id(),
            DIR_CTR.fetch_add(1, AtomicOrdering::SeqCst)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn lib_ext() -> &'static str {
        if cfg!(windows) {
            "dll"
        } else if cfg!(target_os = "macos") {
            "dylib"
        } else {
            "so"
        }
    }

    /// The stub cdylib source (raw ABI, std only): registers two tools
    /// (`stubtool`, `boomtool`), a command (`stubcmd`), a flag
    /// (`stubflag`), a provider (`stubprov/m1`), subscribes
    /// `tool_call` (a blocking decision), and `boomtool` panics (the
    /// fault boundary's trigger).
    const STUB: &str = r#"
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[repr(C)]
struct Cbs {
    on_event: extern "C" fn(*mut c_void, *const u8, *const u8) -> *const u8,
    invoke_tool: extern "C" fn(*mut c_void, *const u8, *const u8) -> *const u8,
    invoke_command: extern "C" fn(*mut c_void, *const u8, *const u8) -> *const u8,
    invoke_shortcut: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    provider_stream_open: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    provider_stream_next: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    provider_stream_close: extern "C" fn(*mut c_void, *const u8),
    on_pane_key: extern "C" fn(*mut c_void, *const u8, *const u8),
    shutdown: extern "C" fn(*mut c_void),
}

#[repr(C)]
struct Api {
    abi_version: u32,
    initial_ctx: *const u8,
    register_tool: extern "C" fn(*mut c_void, *const u8),
    on: extern "C" fn(*mut c_void, *const u8),
    register_command: extern "C" fn(*mut c_void, *const u8),
    register_shortcut: extern "C" fn(*mut c_void, *const u8),
    register_flag: extern "C" fn(*mut c_void, *const u8),
    register_provider: extern "C" fn(*mut c_void, *const u8),
    register_mcp_server: extern "C" fn(*mut c_void, *const u8, *const u8) -> *const u8,
    install_callbacks: extern "C" fn(*mut c_void, *const Cbs),
    get_flag: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    ui_request: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    send_user_message: extern "C" fn(*mut c_void, *const u8),
    append_entry: extern "C" fn(*mut c_void, *const u8, *const u8),
    set_session_name: extern "C" fn(*mut c_void, *const u8),
    set_model: extern "C" fn(*mut c_void, *const u8) -> i32,
    set_thinking_level: extern "C" fn(*mut c_void, *const u8),
    execute_tool: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    exec: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    set_active_tools: extern "C" fn(*mut c_void, *const u8),
    pane_update: extern "C" fn(*mut c_void, *const u8, *const u8),
    pane_close: extern "C" fn(*mut c_void, *const u8),
}

static INITED: AtomicBool = AtomicBool::new(false);

static TOOL: &[u8] = b"{\"name\":\"stubtool\",\"description\":\"d\",\"parameters\":{\"type\":\"object\"}}\0";
static TOOL2: &[u8] = b"{\"name\":\"boomtool\",\"description\":\"d\",\"parameters\":{\"type\":\"object\"}}\0";
static CMD: &[u8] = b"{\"name\":\"stubcmd\",\"description\":\"c\"}\0";
static FLAG: &[u8] = b"{\"name\":\"stubflag\",\"type\":\"string\",\"default\":\"x\"}\0";
static PROV: &[u8] = b"{\"name\":\"stubprov\",\"models\":[{\"provider\":\"stubprov\",\"id\":\"m1\"}]}\0";
static EVT: &[u8] = b"tool_call\0";

thread_local! { static OUT: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(Vec::new()); }
fn out(s: &str) -> *const u8 {
    OUT.with(|b| { let mut b = b.borrow_mut(); b.clear(); b.extend_from_slice(s.as_bytes()); b.push(0); b.as_ptr() })
}

extern "C" fn cb_on_event(_ud: *mut c_void, _name: *const u8, _payload: *const u8) -> *const u8 {
    out("{\"result\":{\"block\":true,\"reason\":\"stub block\"},\"input\":{}}")
}
// The ADR 0006 reliable half: the cdylib catches its own panics (a
// cross-DSO unwind is a foreign exception the host cannot catch) and
// returns the fault marker.
extern "C" fn cb_invoke_tool(_ud: *mut c_void, name: *const u8, _input: *const u8) -> *const u8 {
    let r = std::panic::catch_unwind(|| {
        let n = unsafe { std::ffi::CStr::from_ptr(name as *const _) }.to_str().unwrap_or("");
        match n {
            "boomtool" => panic!("stub panic"),
            "stubtool" => out("{\"content\":[{\"type\":\"text\",\"text\":\"stub ok\"}]}"),
            _ => out("{\"error\":\"unknown tool\"}"),
        }
    });
    match r {
        Ok(p) => p,
        Err(_) => out("{\"error\":\"extension faulted: stub panic\"}"),
    }
}
extern "C" fn cb_invoke_command(_ud: *mut c_void, _name: *const u8, _args: *const u8) -> *const u8 {
    out("{\"ok\":true}")
}
extern "C" fn cb_invoke_shortcut(_ud: *mut c_void, _key: *const u8) -> *const u8 {
    std::ptr::null()
}
extern "C" fn cb_stream_open(_ud: *mut c_void, _req: *const u8) -> *const u8 {
    out("{\"error\":\"no provider\"}")
}
extern "C" fn cb_stream_next(_ud: *mut c_void, _id: *const u8) -> *const u8 {
    std::ptr::null()
}
extern "C" fn cb_stream_close(_ud: *mut c_void, _id: *const u8) {}
extern "C" fn cb_pane_key(_ud: *mut c_void, _id: *const u8, _key: *const u8) {}
extern "C" fn cb_shutdown(_ud: *mut c_void) {
    INITED.store(false, Ordering::SeqCst);
}
static CBS: Cbs = Cbs { on_event: cb_on_event, invoke_tool: cb_invoke_tool, invoke_command: cb_invoke_command, invoke_shortcut: cb_invoke_shortcut, provider_stream_open: cb_stream_open, provider_stream_next: cb_stream_next, provider_stream_close: cb_stream_close, on_pane_key: cb_pane_key, shutdown: cb_shutdown };

#[no_mangle]
pub unsafe extern "C" fn pi_ext_core_init_v2(api: *const Api) -> i32 {
    if api.is_null() { return 1; }
    if (*api).abi_version != 2 { return 1; }
    let u = &INITED as *const AtomicBool as *mut c_void;
    ((*api).register_tool)(u, TOOL.as_ptr() as *const u8);
    ((*api).register_tool)(u, TOOL2.as_ptr() as *const u8);
    ((*api).register_command)(u, CMD.as_ptr() as *const u8);
    ((*api).register_flag)(u, FLAG.as_ptr() as *const u8);
    ((*api).register_provider)(u, PROV.as_ptr() as *const u8);
    ((*api).on)(u, EVT.as_ptr() as *const u8);
    ((*api).install_callbacks)(u, &CBS);
    INITED.store(true, Ordering::SeqCst);
    0
}
"#;

    /// Compiles `src` to `<dir>/libpi-ext-<stem>.<ext>` (the packed
    /// layout's file name) with rustc (std only — no build system).
    fn compile_stub(dir: &Path, stem: &str, src: &str) -> PathBuf {
        let out = dir.join(format!("libpi-ext-{stem}.{}", lib_ext()));
        let src_path = dir.join(format!("{stem}.rs"));
        std::fs::write(&src_path, src).unwrap();
        let st = Command::new("rustc")
            .args(["--edition", "2021", "--crate-type", "cdylib", "-O", "-o"])
            .arg(&out)
            .arg(&src_path)
            .output()
            .expect("running rustc");
        assert!(
            st.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&st.stderr)
        );
        out
    }

    fn sha256_of(path: &Path) -> String {
        let mut h = Sha256::new();
        h.update(std::fs::read(path).unwrap());
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn write_manifest(dir: &Path, entries: &[(&str, u32, &str)]) {
        let exts: Vec<Value> = entries
            .iter()
            .map(|(name, api, sha)| json!({ "name": name, "apiVersion": api, "sha256": sha }))
            .collect();
        std::fs::write(
            dir.join("manifest.json"),
            json!({ "extensions": exts }).to_string(),
        )
        .unwrap();
    }

    struct NullHost;
    impl CoreHost for NullHost {
        fn register_mcp_server(&self, _ext: &str, _name: &str, _cfg: &Value) -> Result<(), String> {
            Ok(())
        }
    }

    fn seed() -> Value {
        json!({ "mode": "headless", "cwd": "/tmp" })
    }

    fn load_packed(dir: &Path) -> (Arc<CoreExtRegistry>, Vec<String>) {
        CoreExtRegistry::load(dir, Box::new(NullHost), &seed())
    }

    #[test]
    fn loads_manifest_verified_library_in_name_order() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tmpdir("load");
        let _s = compile_stub(&tmp, "stub", STUB);
        let p = tmp.join(format!("libpi-ext-stub.{}", lib_ext()));
        write_manifest(&tmp, &[("stub", PI_EXT_CORE_API_VERSION, &sha256_of(&p))]);
        let (reg, report) = load_packed(&tmp);
        assert_eq!(reg.extensions().len(), 1, "{report:?}");
        assert_eq!(reg.extensions()[0].name, "stub");
        assert!(
            report
                .iter()
                .any(|l| l.contains("core extension stub loaded")),
            "{report:?}"
        );
        // The registration landings: tools (2), command, flag, provider,
        // event subscription — attributed through the initing slot
        // (user_data is unknown to the host during the registrations).
        let ext = &reg.extensions()[0];
        assert_eq!(
            ext.all_tools()
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect::<Vec<_>>(),
            vec!["stubtool", "boomtool"]
        );
        assert_eq!(ext.commands()[0].0, "stubcmd");
        assert_eq!(ext.flags()[0]["name"], "stubflag");
        assert!(ext.provider_models().contains_key("stubprov/m1"));
        // The REGISTRY-level seam the TUI's model picker merges (the
        // WP-1210 bug fix 1): after load, the core-ext's model is in the
        // registry's `ext_models()` aggregation — the value the cli
        // merges into the picker's `extra_models` after `set_core`.
        assert!(reg.ext_models().contains_key("stubprov/m1"));
        assert!(ext.subscribed("tool_call"));
        // The active-set rule: no exposure/defaultActive → active.
        assert_eq!(ext.active_tools().len(), 2);
        // The tool round-trip through the callback table.
        let r = ext.invoke_tool("stubtool", &json!({}));
        assert_eq!(r["content"][0]["text"], "stub ok");
        assert!(ext.invoke_tool("nope", &json!({})).get("error").is_some());
        // The command round-trip.
        assert_eq!(ext.invoke_command("stubcmd", "").unwrap()["ok"], true);
        assert!(ext.invoke_command("nope", "").is_err());
        // The decision (the stub blocks).
        let d = ext
            .decision("tool_call", &json!({ "event": { "input": {} } }))
            .unwrap();
        assert_eq!(d["result"]["block"], true);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The documented manifest shape (docs/core-extension-abi.md, "The
    /// packed install layout") — the release workflow's generator emits
    /// exactly this: an `extensions` array with `name`, `apiVersion`,
    /// `sha256` per library. The loader deserializes it STRICTLY (all
    /// keys required + `deny_unknown_fields`): a drift in either
    /// direction makes the whole manifest invalid — every library
    /// refused (the release smoke's load line then fails) instead of a
    /// silently loaded unverified library.
    #[test]
    fn documented_manifest_shape_parses_and_rejects_drift() {
        let doc = r#"{"extensions": [
            { "name": "hello", "apiVersion": 1, "sha256": "0000000000000000000000000000000000000000000000000000000000000000" },
            { "name": "permission-gate", "apiVersion": 1, "sha256": "1111111111111111111111111111111111111111111111111111111111111111" }
        ]}"#;
        let m: Manifest = serde_json::from_str(doc).expect("the documented shape parses");
        assert_eq!(m.extensions.len(), 2);
        assert_eq!(m.extensions[0].name, "hello");
        assert_eq!(m.extensions[0].api_version, 1);
        assert_eq!(m.extensions[0].sha256, "0".repeat(64));
        assert_eq!(m.extensions[1].name, "permission-gate");
        // The drift guard: an unknown key or a missing key rejects the
        // WHOLE manifest (all libraries refused at load).
        assert!(
            serde_json::from_str::<Manifest>(
                r#"{"extensions": [{ "name": "hello", "apiVersion": 1, "sha256": "0000000000000000000000000000000000000000000000000000000000000000", "checksum": "x" }]}"#
            )
            .is_err(),
            "an unknown field must be rejected (deny_unknown_fields)"
        );
        assert!(
            serde_json::from_str::<Manifest>(
                r#"{"extensions": [{ "name": "hello", "apiVersion": 1 }]}"#
            )
            .is_err(),
            "a missing sha256 must be rejected"
        );
        assert!(
            serde_json::from_str::<Manifest>(r#"{}"#).is_err(),
            "a missing extensions array must be rejected"
        );
    }

    #[test]
    fn sha256_mismatch_is_refused() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tmpdir("sha");
        let _s = compile_stub(&tmp, "stub", STUB);
        write_manifest(&tmp, &[("stub", PI_EXT_CORE_API_VERSION, &"0".repeat(64))]);
        let (reg, report) = load_packed(&tmp);
        assert!(reg.is_empty(), "{report:?}");
        assert!(
            report
                .iter()
                .any(|l| l.contains("sha256 mismatch") && l.contains("refused")),
            "{report:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn api_version_mismatch_is_refused() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tmpdir("ver");
        let _s = compile_stub(&tmp, "stub", STUB);
        let p = tmp.join(format!("libpi-ext-stub.{}", lib_ext()));
        write_manifest(&tmp, &[("stub", 999, &sha256_of(&p))]);
        let (reg, report) = load_packed(&tmp);
        assert!(reg.is_empty(), "{report:?}");
        assert!(
            report
                .iter()
                .any(|l| l.contains("apiVersion 999") && l.contains("refused")),
            "{report:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_manifest_refuses_all() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tmpdir("nom");
        let _s = compile_stub(&tmp, "stub", STUB);
        let (reg, report) = load_packed(&tmp);
        assert!(reg.is_empty(), "{report:?}");
        assert!(
            report
                .iter()
                .any(|l| l.contains("unreadable") && l.contains("refused")),
            "{report:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn unlisted_library_is_refused_and_others_load() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tmpdir("unl");
        let _a = compile_stub(&tmp, "a", STUB);
        let _b = compile_stub(&tmp, "b", STUB);
        let pa = tmp.join(format!("libpi-ext-a.{}", lib_ext()));
        // Only `a` is listed; `b` is refused (not in the manifest).
        write_manifest(&tmp, &[("a", PI_EXT_CORE_API_VERSION, &sha256_of(&pa))]);
        let (reg, report) = load_packed(&tmp);
        assert_eq!(reg.extensions().len(), 1, "{report:?}");
        assert_eq!(reg.extensions()[0].name, "a");
        assert!(
            report
                .iter()
                .any(|l| l.contains("b") && l.contains("not in the manifest")),
            "{report:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn empty_dir_is_an_empty_registry() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tmpdir("empty");
        let (reg, report) = load_packed(&tmp);
        assert!(reg.is_empty());
        assert!(report.is_empty(), "{report:?}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The fault boundary end-to-end through the real loader: a
    /// panicking tool call is caught (the in-cdylib catch returns the
    /// [`FAULT_MARKER`]), the host marks the extension faulted, the
    /// extension is skipped for the rest of the session, and a second
    /// (healthy) library keeps working.
    #[test]
    fn faulted_extension_is_skipped_and_others_continue() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tmpdir("fault");
        let _a = compile_stub(&tmp, "aaa", STUB);
        let _b = compile_stub(&tmp, "bbb", STUB);
        let pa = tmp.join(format!("libpi-ext-aaa.{}", lib_ext()));
        let pb = tmp.join(format!("libpi-ext-bbb.{}", lib_ext()));
        write_manifest(
            &tmp,
            &[
                ("aaa", PI_EXT_CORE_API_VERSION, &sha256_of(&pa)),
                ("bbb", PI_EXT_CORE_API_VERSION, &sha256_of(&pb)),
            ],
        );
        let (reg, report) = load_packed(&tmp);
        assert_eq!(reg.extensions().len(), 2, "{report:?}");
        let (aaa, bbb) = (&reg.extensions()[0], &reg.extensions()[1]);
        assert_eq!(aaa.name, "aaa"); // name order
        assert_eq!(bbb.name, "bbb");
        // The fault: `boomtool` panics → the FAULT_MARKER error.
        let r = aaa.invoke_tool("boomtool", &json!({}));
        assert!(
            r.get("error")
                .and_then(Value::as_str)
                .unwrap_or("")
                .contains("fault"),
            "{r:?}"
        );
        assert!(aaa.is_faulted(), "the host must mark the extension faulted");
        // Skipped for the rest of the session: even the healthy tool is
        // refused, and the owner lookups drop it.
        let r = aaa.invoke_tool("stubtool", &json!({}));
        assert!(r.get("error").is_some(), "{r:?}");
        assert!(aaa.decision("tool_call", &json!({})).is_none());
        assert_eq!(
            reg.tool_owner("stubtool").map(|e| e.name.clone()),
            Some("bbb".to_string())
        );
        assert_eq!(
            reg.command_owner("stubcmd").map(|e| e.name.clone()),
            Some("bbb".to_string())
        );
        // The other library works.
        let r = bbb.invoke_tool("stubtool", &json!({}));
        assert_eq!(r["content"][0]["text"], "stub ok");
        // known_tool still sees the faulted registration (the "was in
        // the model's tool set" check).
        assert!(reg.known_tool("boomtool"));
        // The decision fan-out skips the faulted one (bbb's stub also
        // blocks — the answer comes from bbb).
        let d = bbb.decision("tool_call", &json!({})).unwrap();
        assert_eq!(d["result"]["block"], true);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn init_failure_is_a_skip_and_others_survive() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // A stub with a failing abi check (init returns non-zero).
        let bad = STUB.replace("(*api).abi_version != 2", "(*api).abi_version != 42");
        let tmp = tmpdir("initfail");
        let _a = compile_stub(&tmp, "good", STUB);
        let _b = compile_stub(&tmp, "zzbad", &bad);
        let pa = tmp.join(format!("libpi-ext-good.{}", lib_ext()));
        let pb = tmp.join(format!("libpi-ext-zzbad.{}", lib_ext()));
        write_manifest(
            &tmp,
            &[
                ("good", PI_EXT_CORE_API_VERSION, &sha256_of(&pa)),
                ("zzbad", PI_EXT_CORE_API_VERSION, &sha256_of(&pb)),
            ],
        );
        let (reg, report) = load_packed(&tmp);
        // `zzbad` (a later name) fails its version check; `good` (loaded
        // first) still works — a failed init never poisons the run.
        assert_eq!(reg.extensions().len(), 1, "{report:?}");
        assert_eq!(reg.extensions()[0].name, "good");
        assert!(
            report
                .iter()
                .any(|l| l.contains("zzbad") && l.contains("init failed")),
            "{report:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The WP-1210 bug fix 2 seam: the host-side diagnostics (the fault
    /// mark, the collision lines) go through the `CoreHost::log` seam —
    /// NEVER raw `eprintln!` (in TUI mode the process stderr targets the
    /// terminal the TUI renders into; a mid-session fault line would
    /// corrupt the frame). The capturing host asserts the lines arrive
    /// via `log`.
    #[derive(Clone)]
    struct CapturingHost {
        lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl CoreHost for CapturingHost {
        fn register_mcp_server(&self, _ext: &str, _name: &str, _cfg: &Value) -> Result<(), String> {
            Ok(())
        }
        fn log(&self, line: &str) {
            self.lines
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(line.to_string());
        }
    }

    #[test]
    fn fault_line_goes_through_the_host_log_seam() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tmpdir("diagfault");
        let _s = compile_stub(&tmp, "stub", STUB);
        let p = tmp.join(format!("libpi-ext-stub.{}", lib_ext()));
        write_manifest(&tmp, &[("stub", PI_EXT_CORE_API_VERSION, &sha256_of(&p))]);
        let lines: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (reg, _report) = CoreExtRegistry::load(
            &tmp,
            Box::new(CapturingHost {
                lines: lines.clone(),
            }),
            &seed(),
        );
        let ext = &reg.extensions()[0];
        // `boomtool` panics (the cdylib catches it → the FAULT_MARKER
        // error) → the host marks the extension faulted.
        ext.invoke_tool("boomtool", &json!({}));
        assert!(ext.is_faulted(), "the host must mark the extension faulted");
        let got = lines.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(
            got.iter()
                .any(|l| l.contains("faulted") && l.contains("stub")),
            "the fault line must go through CoreHost::log: {got:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn collision_lines_go_through_the_host_log_seam() {
        let _g = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Two libraries, the SAME flag name (and command + shortcut
        // names — one line per collision category).
        let tmp = tmpdir("diagcol");
        let a = compile_stub(&tmp, "alpha", STUB);
        let b = compile_stub(&tmp, "beta", STUB);
        write_manifest(
            &tmp,
            &[
                ("alpha", PI_EXT_CORE_API_VERSION, &sha256_of(&a)),
                ("beta", PI_EXT_CORE_API_VERSION, &sha256_of(&b)),
            ],
        );
        let lines: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (reg, _report) = CoreExtRegistry::load(
            &tmp,
            Box::new(CapturingHost {
                lines: lines.clone(),
            }),
            &seed(),
        );
        assert_eq!(reg.extensions().len(), 2);
        // The aggregations log the collisions (the earlier extension
        // wins each one).
        assert_eq!(reg.flags().len(), 1);
        assert_eq!(reg.commands().len(), 1);
        assert_eq!(reg.shortcuts().len(), 0, "the stub registers no shortcuts");
        let got = lines.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for what in ["core flag collision", "core command collision"] {
            assert!(
                got.iter().any(|l| l.contains(what)),
                "'{what}' must go through CoreHost::log: {got:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
