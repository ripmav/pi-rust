//! The core extension target (WP-1206,
//! [ADR 0006](../docs/adr/0006-core-extensions-load-in-process-as-so.md)):
//! the in-process cdylib binding of the same [`pi`] API. The host (core)
//! `dlopen`s the extension's `.so`, calls its `pi_ext_core_init_v2` entry
//! with a [`PiCoreApi`] vtable, and drives it afterwards — JSON payloads
//! across the boundary, extension state behind an opaque `user_data`
//! pointer.
//!
//! A cdylib's entry is:
//!
//! ```ignore
//! #[no_mangle]
//! pub unsafe extern "C" fn pi_ext_core_init_v2(api: *const pi_ext::core::PiCoreApi) -> i32 {
//!     // SAFETY: the host passes a valid vtable for the init call.
//!     pi_ext::core::init(api, MyExtension::default())
//! }
//! ```
//!
//! **Contract** (v2, [`PI_EXT_CORE_API_VERSION`]): the full payload
//! shapes, the string-ownership convention and the error convention are
//! documented in `docs/core-extension-abi.md` — the in-process
//! counterpart of `docs/bridge-protocol.md`, over the same
//! [`crate::wire`] types.
//!
//! - **Version negotiation**: the host fills `PiCoreApi.abi_version`;
//!   a mismatch is a clean init failure (non-zero return), never a
//!   crash.
//! - **Fault boundary (ADR 0006)**: every core→extension call is
//!   wrapped in `catch_unwind` on **both** sides. The trampoline catches
//!   inside the cdylib (a cross-DSO panic is a foreign exception the
//!   host's runtime cannot catch — it would abort), marks the
//!   extension faulted (refused for the rest of the session, logged,
//!   [`FAULT_MARKER`] error), and the host mirrors this with its own
//!   `catch_unwind` + the marker.
//! - **Shared runtime core**: the host→extension callbacks reuse the
//!   same dispatch core as the stdio v6 process runtime
//!   ([`crate::dispatch`]) — the `Extension` API is bound to either
//!   transport, the semantics are one.

use crate::dispatch;
use crate::pi::{
    AgentToolResult, ExecResult, Extension, ExtensionContext, ExtensionTransport, ExtensionUI,
    NotifyKind, Pane, PaneDescriptor, PaneHost, Pi, SendUserMessageOptions, UiDialogOptions,
};
use crate::wire::{
    AgentMessage, AssistantMessageEvent, ContentBlock, MessageContent, ModelRef, PaneBlocked,
    PaneKeyInput, ProviderStreamOptions, ReadyTool, UiRequest,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::{c_void, CStr, CString};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

/// The core extension ABI version (`PI_EXT_CORE_API_VERSION`). A host
/// with any other `abi_version` is rejected at init (clean failure,
/// never a crash).
///
/// v2 (WP-1216 bug fix): the `get_active_tools` slot — the extension's
/// `pi.getActiveTools` reads the host's LIVE active set (the load-time
/// `activeTools` seed could not see tools added after load, e.g. late
/// MCP `direct` tools). Per the evolution policy the entry suffix moved
/// with the version (`pi_ext_core_init_v2`).
pub const PI_EXT_CORE_API_VERSION: u32 = 2;

/// The entry symbol every core-extension cdylib must export.
pub const ENTRY_SYMBOL: &str = "pi_ext_core_init_v2";

/// The prefix of the error a faulted extension returns for every
/// call (the host's fault marker: match this prefix to mark the
/// extension faulted and skip it for the rest of the session).
pub const FAULT_MARKER: &str = "extension faulted";

/// The C ABI vtable the host (core) provides to the extension: fixed
/// struct of function pointers mirroring the bridge command surface
/// (docs/bridge-protocol.md). All payloads are NUL-terminated UTF-8
/// JSON (the wire types); a returned string is valid until the next
/// vtable call **on the same thread** — the caller copies it first
/// (the provider-plugin-ABI convention). `user_data` is the
/// extension's opaque state pointer: extension-owned, echoed back by
/// the host, never freed by it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PiCoreApi {
    /// The host's ABI version (checked against
    /// [`PI_EXT_CORE_API_VERSION`]).
    pub abi_version: u32,
    /// The host's initial context seed (JSON: `{ mode, hasUi?, cwd?,
    /// sessionName?, model?, thinkingLevel?, paneTimeoutMs? }`) or NULL
    /// (defaults: the host process's cwd, headless, the 30 s pane
    /// timeout). The pointer must stay valid for the INIT CALL (the
    /// extension copies the seed during init); the STRUCT itself stays
    /// valid for the extension's whole lifetime (the host stores it
    /// with the loaded extension — the extension holds a `&'static`
    /// reference into the vtable slots).
    pub initial_ctx: *const u8,
    /// `register_tool` — `ready.tools` entry JSON.
    pub register_tool: extern "C" fn(*mut c_void, *const u8),
    /// `on(event)` — subscribe to a v6 event name (F&F or decision);
    /// the host only sends subscribed events.
    pub on: extern "C" fn(*mut c_void, *const u8),
    /// `register_command` — `{ name, description? }`.
    pub register_command: extern "C" fn(*mut c_void, *const u8),
    /// `register_shortcut` — `{ key, description? }`.
    pub register_shortcut: extern "C" fn(*mut c_void, *const u8),
    /// `register_flag` — `ready.flags` entry JSON (minus
    /// `extensionPath`).
    pub register_flag: extern "C" fn(*mut c_void, *const u8),
    /// `register_provider` — `ready.providers` entry JSON
    /// (`{ name, models: [{ provider, id, api?, name? }] }`).
    pub register_provider: extern "C" fn(*mut c_void, *const u8),
    /// `register_mcp_server` — name + `McpServerConfig` JSON; NULL =
    /// hosted, non-NULL = the host's typed error string.
    pub register_mcp_server: extern "C" fn(*mut c_void, *const u8, *const u8) -> *const u8,
    /// Installs the host→extension callback table (once, during init).
    pub install_callbacks: extern "C" fn(*mut c_void, *const PiCoreExtCallbacks),
    /// `get_flag` — the host's CLI value for `--<name>` (JSON) or NULL
    /// (no occurrence); the extension applies the kind coercion + the
    /// registered default.
    pub get_flag: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    /// `ui_request` — `extension_ui_request` JSON; a dialog method
    /// (`select`/`confirm`/`input`/`editor`) → the
    /// `extension_ui_response` JSON, a fire-and-forget method → NULL.
    pub ui_request: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    /// `send_user_message` — `{ text, images? }`.
    pub send_user_message: extern "C" fn(*mut c_void, *const u8),
    /// `append_entry` — customType + data JSON (the core is the source
    /// of truth and persists it).
    pub append_entry: extern "C" fn(*mut c_void, *const u8, *const u8),
    /// `set_session_name` — the new name.
    pub set_session_name: extern "C" fn(*mut c_void, *const u8),
    /// `set_model` — `ModelRef` JSON; 1 = switched, 0 = not (e.g. no
    /// auth for the provider).
    pub set_model: extern "C" fn(*mut c_void, *const u8) -> i32,
    /// `set_thinking_level` — the level.
    pub set_thinking_level: extern "C" fn(*mut c_void, *const u8),
    /// `execute_tool` — `{ toolCallId, toolName, input }` →
    /// `AgentToolResult` JSON or `{"error": …}`.
    pub execute_tool: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    /// `exec` — `{ command, args }` → `ExecResult` JSON (`{ stdout,
    /// stderr, code, killed, truncated }`).
    pub exec: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    /// `set_active_tools` — a JSON array of names. The host REPLACES the
    /// active tool set with it (WP-1216: functional — the core filters
    /// the model's tool declarations by the names, unknown names match
    /// nothing; the seed is the core's full set at load — built-ins +
    /// MCP `direct` tools + the extensions' model-visible tools). The
    /// slot is kept for ABI stability (the v1 layout is frozen); a host
    /// without an active-set mechanism may no-op it.
    pub set_active_tools: extern "C" fn(*mut c_void, *const u8),
    /// `pane_update` — pane id + `PaneDescriptor` JSON. The pane opens
    /// on the component's first host call (`update` or `next_key` — the
    /// shared lazy-open semantics in `dispatch::PaneState`); this first
    /// update is the open signal the host tracks (the core vtable has
    /// no `pane_open` slot).
    pub pane_update: extern "C" fn(*mut c_void, *const u8, *const u8),
    /// `pane_close` — pane id (the component called `done`; the result
    /// resolves extension-side and does not cross).
    pub pane_close: extern "C" fn(*mut c_void, *const u8),
    /// `get_active_tools` — the host's LIVE active tool names (a JSON
    /// array — the core's `merged_tool_defs` universe, minus any
    /// `set_active_tools` override in flight). v1's load-time
    /// `activeTools` seed was the extension's view; v2 reads the live
    /// set, so a mid-session snapshot captures tools added after load
    /// (late MCP `direct` tools) and another extension's set. NULL =
    /// the host has no live-set mechanism (the extension keeps its
    /// local mirror — the v1 behavior).
    pub get_active_tools: extern "C" fn(*mut c_void) -> *const u8,
}

// SAFETY: the vtable is a table of `extern "C" fn` pointers (Send +
// Sync by nature) + the ABI version + `initial_ctx` — a seed pointer
// the host keeps valid for the INIT CALL only (the extension copies
// the seed during init, single-threaded, before any callback is
// installed; nothing reads it afterwards). The host stores the struct
// WITH the loaded extension (`CoreExt`, registry-owned, process-
// lifetime) and never moves it after init (the WP-1213 lifetime fix —
// the extension holds a `&'static` reference into it).
unsafe impl Send for PiCoreApi {}
unsafe impl Sync for PiCoreApi {}

/// The host→extension callback table the extension installs via
/// [`PiCoreApi::install_callbacks`] (one per cdylib — one extension).
///
/// **Fault boundary (ADR 0006)**: the trampolines are plain `C`-ABI
/// and **never unwind** — each wraps its dispatch in `catch_unwind`
/// *inside the cdylib* (where the panic is native to the runtime).
/// Why not let the raw panic cross into the host's `catch_unwind`? The
/// host and the cdylib are separate Rust runtime instances: a panic
/// unwinding across the DSO boundary is a *foreign exception* the
/// host's `catch_unwind` cannot catch (it would abort). So: a panic
/// marks the extension faulted ([`CoreState`] flag, logged) and the
/// call returns the [`FAULT_MARKER`] error; a faulted extension
/// refuses every further call. The host mirrors the boundary with its
/// own `catch_unwind` (the ADR safety-net backstop) + the marker.
///
/// The trampolines do **name-based dispatch** through the shared
/// dispatch core (the same logic as the stdio v6 process runtime): the
/// registration identity is the name, like on the bridge.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PiCoreExtCallbacks {
    /// A fire-and-forget or decision event. `payload` is the command
    /// JSON (the bridge wire shape minus `id`). F&F → NULL; decision →
    /// the `data` JSON (may be `"null"`).
    pub on_event: extern "C" fn(*mut c_void, *const u8, *const u8) -> *const u8,
    /// Execute a registered tool. → `AgentToolResult` JSON or
    /// `{"error": …}` (unknown tool).
    pub invoke_tool: extern "C" fn(*mut c_void, *const u8, *const u8) -> *const u8,
    /// Execute a registered command. → the handler's result JSON
    /// (`"null"` when it returned `None`) or `{"error": …}` (unknown
    /// name).
    pub invoke_command: extern "C" fn(*mut c_void, *const u8, *const u8) -> *const u8,
    /// Dispatch a registered shortcut (case-insensitive key). → NULL on
    /// success, `{"error": …}` when no shortcut owns the key.
    pub invoke_shortcut: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    /// Start a provider stream (`{ streamId, model, messages, options }`
    /// — the `provider_stream` shape). → `{"streamId": …}` or
    /// `{"error": …}`.
    pub provider_stream_open: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    /// The next stream event (`AssistantMessageEvent` JSON), blocking
    /// per event (provider-plugin-ABI `stream_next`); NULL once the
    /// stream has ended (after the terminal `done`/`error`).
    pub provider_stream_next: extern "C" fn(*mut c_void, *const u8) -> *const u8,
    /// Free the stream state (idempotent).
    pub provider_stream_close: extern "C" fn(*mut c_void, *const u8),
    /// A TUI key for an open pane (`PaneKeyInput` JSON). The host must
    /// pump pane keys from a thread other than the one blocked in the
    /// trampoline that opened the pane (the TUI event loop).
    pub on_pane_key: extern "C" fn(*mut c_void, *const u8, *const u8),
    /// Release the extension state (idempotent; the host calls it
    /// best-effort before `dlclose`). After it, the host must not call
    /// any callback.
    pub shutdown: extern "C" fn(*mut c_void),
}

// =====================================================================
// state behind user_data
// =====================================================================

/// The core-target pane capability timeout (v1 default, ms). The stdio
/// target negotiates the capability timeout in the init handshake; the
/// core target has no handshake, so the host overrides it in the
/// `initial_ctx` seed (`paneTimeoutMs`) when it wants another value.
/// The extension enforces the timeout *itself* — the host thread
/// blocked in the trampoline cannot time a pane out (the pane's
/// lifetime is extension-side).
const DEFAULT_PANE_TIMEOUT_MS: u64 = 30_000;

/// A live provider stream (the provider-plugin-ABI poll shape).
struct CoreStreamState {
    rx: mpsc::UnboundedReceiver<AssistantMessageEvent>,
    terminal: bool,
}

/// The extension state behind the opaque `user_data` pointer
/// (extension-owned; freed by [`PiCoreExtCallbacks::shutdown`]).
struct CoreState {
    /// The host vtable. The host contract (docs/core-extension-abi.md)
    /// keeps it valid for the extension's whole lifetime, so the state
    /// stores it as a `'static` reference (one documented
    /// lifetime-extension, at `init_inner`).
    api: &'static PiCoreApi,
    /// The extension (the handlers the callbacks dispatch to).
    ext: Arc<dyn Extension>,
    /// The `pi` object (registrations + the vtable transport).
    pi: Arc<Pi>,
    /// The live context view (model / thinking level move on events).
    ctx: Mutex<ExtensionContext>,
    /// The `on(event)` subscriptions (the host sends only these).
    events: Vec<String>,
    /// The extension's runtime (handlers are async; the trampolines
    /// block on it — provider-plugin-ABI style).
    rt: tokio::runtime::Runtime,
    /// The pane capability timeout (ms) — the `initial_ctx` seed's
    /// `paneTimeoutMs`, or [`DEFAULT_PANE_TIMEOUT_MS`].
    pane_timeout_ms: u64,
    /// Open custom panes: id → state (the shared dispatch-core state —
    /// the pane's open/close/end semantics live in `dispatch::PaneState`,
    /// one for both transports).
    panes: Mutex<HashMap<String, dispatch::PaneState>>,
    /// Open provider streams: streamId → state.
    streams: Mutex<HashMap<String, CoreStreamState>>,
    /// The ADR 0006 fault flag (set by the fault boundary; a faulted
    /// extension refuses every further call).
    faulted: AtomicBool,
    /// Correlation ids (dialogs / panes / tool calls).
    next_id: AtomicU64,
    /// The active tool set the extension's view holds (`pi.getActiveTools`):
    /// the `activeTools` seed, refreshed by the host's LIVE set on every
    /// `getActiveTools` (v2 — the port queries the host, so tools added
    /// after load and other extensions' sets are visible), and replaced
    /// by each of the extension's own `setActiveTools` calls. The host's
    /// live set is authoritative for the model's declarations; this
    /// mirror is the port's view + the fallback when the host's
    /// `get_active_tools` slot returns NULL (no live-set mechanism).
    active_tools: Mutex<Vec<String>>,
}

impl CoreState {
    fn next(&self, prefix: &str) -> String {
        format!("{prefix}-{}", self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    /// The `done(result)` value if the component called `done` (stored
    /// before resolving, readable even as the factory task finishes).
    fn pane_result(&self, id: &str) -> Option<Value> {
        self.panes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .and_then(|p| p.result())
    }

    /// The single `pane_close` (the shared idempotent-close semantics;
    /// only for an opened pane — the host closes only panes it opened).
    fn close_pane_once(&self, id: &str) {
        let fire = {
            let panes = self.panes.lock().unwrap_or_else(|e| e.into_inner());
            panes.get(id).map(|p| p.close_once()).unwrap_or(false)
        };
        if fire {
            let id_c = to_cstr(id);
            // The vtable contract for the call's duration (the host copies strings during the call).
            (self.api.pane_close)(ud(self), id_c.as_ptr());
        }
    }
}

/// The user_data pointer for this state.
fn ud(st: &CoreState) -> *mut c_void {
    st as *const CoreState as *mut c_void
}

// One instance per cdylib (one extension per library). Null state =
// not initialized or already shut down.
static INITIALIZED: AtomicBool = AtomicBool::new(false);
static STATE: AtomicPtr<CoreState> = AtomicPtr::new(std::ptr::null_mut());

/// The extension state behind `user_data` (`None` = not initialized
/// or already shut down — the callback no-ops; a mismatched pointer is
/// the post-shutdown case, also `None`).
fn state(user_data: *mut c_void) -> Option<&'static CoreState> {
    let installed = STATE.load(Ordering::Acquire);
    if installed.is_null() || installed != user_data as *mut CoreState {
        return None;
    }
    // SAFETY: `installed` is the Box pointer this library made and has
    // not been freed (shutdown swaps it out of STATE first).
    Some(unsafe { &*installed })
}

/// The panic payload's message. The trampoline's `catch_unwind`
/// carries the payload — there is deliberately **no process-global
/// panic hook** on the core target: the cdylib shares the host's
/// process, so a global "last panic" slot could carry a non-extension
/// panic message into the fault report (the stdio target's hook is
/// safe — the extension *is* its own process). A tokio task's
/// `JoinError` carries no payload, so a panicking *factory task*
/// surfaces with the generic fallback below.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "extension handler panicked".into())
}

// =====================================================================
// init
// =====================================================================

/// A no-op [`Extension`] holding the state's `ext` slot until
/// `ext.init` finished (the host cannot call the callbacks before
/// `install_callbacks`, so the placeholder is never dispatched to).
struct UninitExt;

impl Extension for UninitExt {}

/// Tears down a partially-created init state if `init_inner` unwinds
/// before installing it (a panicking `init` must not leak the state —
/// including the tokio runtime and its worker threads). A successful
/// init takes the pointer out; the guard's `Drop` then no-ops.
struct InitTakedown {
    state: *mut CoreState,
}

impl InitTakedown {
    /// The successful-init handoff: disarms the guard and returns the
    /// pointer for `STATE`.
    fn complete(mut self) -> *mut CoreState {
        let p = self.state;
        self.state = std::ptr::null_mut();
        p
    }
}

impl Drop for InitTakedown {
    fn drop(&mut self) {
        if self.state.is_null() {
            return;
        }
        // SAFETY: this library made the Box and has not installed it
        // (unwind before `complete`); the callbacks are not installed
        // yet, so nothing else can reference the state. Dropping the
        // state drops the runtime — `Runtime::drop` blocks until the
        // worker threads have exited.
        unsafe { drop(Box::from_raw(self.state)) };
    }
}

/// The cdylib entry helper: what `pi_ext_core_init_v2` calls. Runs
/// `Extension::init` with a [`Pi`] bound to the vtable, registers the
/// collected registrations with the host (the `ready` snapshot in one
/// pass, incl. the load-time MCP forwards), and installs the callback
/// table.
///
/// Returns 0 on success; non-zero = a clean init failure (NULL api,
/// ABI version mismatch, already initialized, panicking `init`) — the
/// host must skip the extension, never crash, and discard anything
/// registered during the failed init.
///
/// # Safety
/// `api` must be NULL or point to a valid `PiCoreApi` that the host
/// keeps valid for the duration of the call (the extension copies what
/// it needs).
pub unsafe fn init<E: Extension + 'static>(api: *const PiCoreApi, ext: E) -> i32 {
    if api.is_null() {
        eprintln!("[pi-ext] core init: NULL PiCoreApi — init failed");
        return 1;
    }
    // SAFETY: the caller's contract (see the `# Safety` section) — the
    // host keeps the vtable valid for the init call; the extension
    // copies what it needs.
    let api = unsafe { &*api };
    if api.abi_version != PI_EXT_CORE_API_VERSION {
        eprintln!(
            "[pi-ext] core init: ABI version mismatch (host {}, extension {PI_EXT_CORE_API_VERSION}) — init failed",
            api.abi_version
        );
        return 1;
    }
    if INITIALIZED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        eprintln!("[pi-ext] core init: already initialized — init failed");
        return 1;
    }
    // A panicking `init` is a clean failure (the state is not
    // installed, torn down, and the flag is released so a later init
    // may succeed).
    match catch_unwind(AssertUnwindSafe(|| init_inner::<E>(api, ext))) {
        Ok(ptr) => {
            STATE.store(ptr, Ordering::Release);
            0
        }
        Err(payload) => {
            eprintln!(
                "[pi-ext] core init: extension init panicked: {} — init failed",
                panic_message(&*payload)
            );
            INITIALIZED.store(false, Ordering::SeqCst);
            1
        }
    }
}

/// The host's initial context seed (the `initial_ctx` JSON).
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct CoreInitContext {
    mode: String,
    has_ui: bool,
    cwd: String,
    session_name: Option<String>,
    model: Option<ModelRef>,
    thinking_level: Option<String>,
    /// The pane capability timeout override (ms) — the core target's
    /// counterpart of the stdio handshake's negotiated `timeoutMs`
    /// (the core target has no handshake).
    pane_timeout_ms: Option<u64>,
    /// The core's active tool names at load time (the `activeTools`
    /// seed — the port mirror's STARTING point; v2: `pi.getActiveTools`
    /// reads the host's live set on every call, the seed is the
    /// fallback view only — the host's live set is authoritative on
    /// both sides).
    active_tools: Option<Vec<String>>,
    /// The host's diagnostic log file (in-process hosts — the Rust
    /// core in TUI mode): init-phase lines (the `ready` report, a
    /// rejected load-time MCP forward) are appended there instead of
    /// raw stderr, which would leak onto the terminal before the TUI
    /// takes the screen (usability audit 2026-12-03, P2-8).
    log_file: Option<String>,
}

/// An init-phase diagnostic. The Rust core is an IN-PROCESS host: a raw
/// `eprintln!` before the TUI takes the screen leaks onto the terminal
/// (the six `[pi-ext] core extension ready` lines — usability audit
/// 2026-12-03 P2-8), so when `initial_ctx` carries a `logFile` the line
/// is appended there. `None` (headless, the standalone dlopen test
/// hosts) or an unopenable file → stderr, as before.
fn init_log(log_file: &Option<String>, msg: &str) {
    use std::io::Write as _;
    let opened = log_file.as_deref().and_then(|p| {
        std::fs::File::options()
            .create(true)
            .append(true)
            .open(p)
            .ok()
    });
    match opened {
        Some(mut f) => {
            let _ = writeln!(f, "{msg}");
        }
        None => eprintln!("{msg}"),
    }
}

fn init_inner<E: Extension + 'static>(api: &PiCoreApi, ext: E) -> *mut CoreState {
    // The host contract keeps the vtable valid for the extension's
    // lifetime — extend the borrow once, here, so the state can hold
    // a plain reference (no per-call deref).
    // SAFETY: documented host contract — the host owns the vtable and
    // keeps it valid until after `shutdown`.
    let api: &'static PiCoreApi = unsafe { std::mem::transmute(api) };
    // 1. the context seed (NULL → defaults: the host process's cwd,
    //    headless; a bad payload → logged defaults).
    let seed = if api.initial_ctx.is_null() {
        CoreInitContext {
            cwd: std::env::current_dir()
                .map(|d| d.display().to_string())
                .unwrap_or_default(),
            ..Default::default()
        }
    } else {
        let s = read_cstr(api.initial_ctx);
        serde_json::from_str::<CoreInitContext>(&s).unwrap_or_else(|e| {
            eprintln!("[pi-ext] core init: bad initial_ctx ({e}) — defaults");
            CoreInitContext::default()
        })
    };
    let ctx = ExtensionContext {
        mode: seed.mode,
        has_ui: seed.has_ui,
        cwd: seed.cwd,
        session_name: seed.session_name,
        model: seed.model,
        thinking_level: seed.thinking_level,
        ui: Arc::new(crate::pi::NullUi), // Pi::new re-wires it from the transport
    };
    // 2. the vtable transport + the pi object (the back-pointer is
    //    patched in once the state exists).
    let slot = Arc::new(AtomicPtr::new(std::ptr::null_mut::<CoreState>()));
    let transport = CoreTransport {
        slot: Arc::clone(&slot),
    };
    let pi = Pi::new(ctx, Box::new(transport));
    // 3. the state (user_data from here on) — it must exist *before*
    //    `ext.init` runs, because init-time `pi.*` calls cross the
    //    vtable with the user_data pointer. The live context view is
    //    cloned before the `pi` moves into the state; the extension
    //    itself is swapped in after `ext.init` (a no-op placeholder
    //    holds the slot until then — the host cannot call the
    //    callbacks yet: they are not installed).
    let live_ctx = pi.ctx().clone();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("core extension: building the tokio runtime");
    let state = Box::new(CoreState {
        api,
        ext: Arc::new(UninitExt) as Arc<dyn Extension>,
        pi: Arc::new(pi),
        ctx: Mutex::new(live_ctx),
        events: Vec::new(),
        rt,
        pane_timeout_ms: seed.pane_timeout_ms.unwrap_or(DEFAULT_PANE_TIMEOUT_MS),
        panes: Mutex::new(HashMap::new()),
        streams: Mutex::new(HashMap::new()),
        faulted: AtomicBool::new(false),
        next_id: AtomicU64::new(0),
        active_tools: Mutex::new(seed.active_tools.unwrap_or_default()),
    });
    let state_ptr = Box::into_raw(state);
    slot.store(state_ptr, Ordering::Release);
    // A panic anywhere below (a panicking `init`, a host vtable call
    // that unwinds) must not leak the state — the guard tears down the
    // partially-created state (incl. the runtime) on unwind; the
    // successful path completes it.
    let takedown = InitTakedown { state: state_ptr };
    // 4. run the extension's init (a panic → caught in `init`). The
    //    `&mut Pi` is derived from the state's Arc — sound here:
    //    single-threaded window (the host is inside our init call),
    //    no other reference to the `Pi` exists, and the callbacks are
    //    not installed yet, so nothing can touch the `Pi` concurrently.
    // SAFETY: unique-access window, documented above — the cast to a
    // mutable pointer is valid because no other reference exists.
    let pi_ptr = unsafe { std::sync::Arc::as_ptr(&(*state_ptr).pi) } as *mut Pi;
    let pi_mut: &mut Pi = unsafe { &mut *pi_ptr };
    let mut ext = ext;
    ext.init(pi_mut);
    // 4b. swap in the real extension + its event subscriptions.
    let events: Vec<String> = ext.events().into_iter().map(str::to_string).collect();
    // SAFETY: same unique window — the callbacks are not installed yet.
    unsafe {
        (*state_ptr).ext = Arc::new(ext) as Arc<dyn Extension>;
        (*state_ptr).events = events;
    }
    // A fresh reference after the raw write (the previous one is dead).
    // SAFETY: `state_ptr` is still unique and valid.
    let state: &CoreState = unsafe { &*state_ptr };
    // 5. the host registry (the `ready` snapshot, registration order).
    for t in state.pi.tools() {
        let entry = ReadyTool {
            name: t.name.clone(),
            label: t.label.clone(),
            description: t.description.clone(),
            prompt_snippet: t.prompt_snippet.clone(),
            parameters: t.parameters.clone(),
            exposure: t.exposure.clone(),
            default_active: t.default_active,
        };
        let s = serde_json::to_string(&entry).unwrap();
        let c = to_cstr(&s);
        // The vtable contract for the call's duration (the host copies strings during the call).
        (api.register_tool)(ud(state), c.as_ptr());
    }
    for name in &state.events {
        let c = to_cstr(name);
        // The vtable contract for the call's duration (the host copies strings during the call).
        (api.on)(ud(state), c.as_ptr());
    }
    for c_ in state.pi.commands() {
        let payload = json!({ "name": c_.name, "description": c_.description });
        let s = serde_json::to_string(&payload).unwrap();
        let c = to_cstr(&s);
        // The vtable contract for the call's duration (the host copies strings during the call).
        (api.register_command)(ud(state), c.as_ptr());
    }
    for s_ in state.pi.shortcuts() {
        let payload = json!({ "key": s_.key, "description": s_.description });
        let s = serde_json::to_string(&payload).unwrap();
        let c = to_cstr(&s);
        // The vtable contract for the call's duration (the host copies strings during the call).
        (api.register_shortcut)(ud(state), c.as_ptr());
    }
    for f in state.pi.flags() {
        let payload = json!({
            "name": f.name,
            "description": f.description,
            "type": f.kind.as_str(),
            "default": f.default,
        });
        let s = serde_json::to_string(&payload).unwrap();
        let c = to_cstr(&s);
        // The vtable contract for the call's duration (the host copies strings during the call).
        (api.register_flag)(ud(state), c.as_ptr());
    }
    for p in state.pi.providers() {
        let payload = json!({
            "name": p.name,
            "models": p
                .config
                .models
                .iter()
                .map(|m| json!({ "provider": p.name, "id": m.id, "api": m.api, "name": m.name }))
                .collect::<Vec<_>>(),
        });
        let s = serde_json::to_string(&payload).unwrap();
        let c = to_cstr(&s);
        // The vtable contract for the call's duration (the host copies strings during the call).
        (api.register_provider)(ud(state), c.as_ptr());
    }
    // The load-time MCP forwards (sidecar order: before the init
    // answer); a rejected forward is a typed stderr line, never an
    // init failure (the bridge's `extension_error` model).
    for m in state.pi.mcp_servers() {
        let name_c = to_cstr(&m.name);
        let config = serde_json::to_string(&m.config).unwrap();
        let config_c = to_cstr(&config);
        // The vtable contract for the call's duration (the host copies strings during the call).
        let err = (api.register_mcp_server)(ud(state), name_c.as_ptr(), config_c.as_ptr());
        if !err.is_null() {
            init_log(
                &seed.log_file,
                &format!(
                    "[pi-ext] register_mcp_server(\"{}\") was not hosted by the core: {}",
                    m.name,
                    read_cstr(err)
                ),
            );
        }
    }
    // 6. the callback table (the host→extension dispatch).
    static CB: PiCoreExtCallbacks = PiCoreExtCallbacks {
        on_event: cb_on_event,
        invoke_tool: cb_invoke_tool,
        invoke_command: cb_invoke_command,
        invoke_shortcut: cb_invoke_shortcut,
        provider_stream_open: cb_provider_stream_open,
        provider_stream_next: cb_provider_stream_next,
        provider_stream_close: cb_provider_stream_close,
        on_pane_key: cb_on_pane_key,
        shutdown: cb_shutdown,
    };
    (api.install_callbacks)(ud(state), &CB);
    init_log(
        &seed.log_file,
        &format!(
            "[pi-ext] core extension ready: {} tools, {} commands, {} providers (events: {})",
            state.pi.tools().len(),
            state.pi.commands().len(),
            state.pi.providers().len(),
            state.events.join(", ")
        ),
    );
    takedown.complete()
}

// =====================================================================
// boundary helpers (provider-plugin-ABI string convention)
// =====================================================================

/// A NUL-terminated C string wrapper whose `as_ptr()` yields the vtable's
/// `*const u8` byte-pointer param type. Portable across platforms where
/// `c_char` is `i8` (x86_64) or `u8` (aarch64): the vtable declares string
/// params as `*const u8`, but `CString::as_ptr()` returns `*const c_char`
/// (`*const i8` on x86_64). The `as *const u8` is a behavior-preserving
/// byte-pointer reinterpretation (a no-op where `c_char` is already `u8`).
pub(crate) struct CStr8(CString);
impl CStr8 {
    pub(crate) fn as_ptr(&self) -> *const u8 {
        // The cast is a no-op where `c_char` is already `u8` (aarch64).
        #[allow(clippy::unnecessary_cast)]
        {
            self.0.as_ptr() as *const u8
        }
    }
}

/// A NUL-terminated copy; the buffer lives to the end of the call —
/// the host must copy during the call. (A JSON payload with an
/// interior NUL — possible only inside a string — is stripped; host
/// payloads never carry raw NULs.)
pub(crate) fn to_cstr(s: &str) -> CStr8 {
    CStr8(CString::new(s).unwrap_or_else(|_| CString::new(s.replace('\0', "")).unwrap()))
}

/// A NUL-terminated UTF-8 string from the host into an owned `String`
/// (the host copies before the next call — the ownership convention).
pub(crate) fn read_cstr(p: *const u8) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the vtable contract — every non-NULL return is a valid
    // NUL-terminated UTF-8 string for the duration of the call.
    unsafe { CStr::from_ptr(p as *const _) }
        .to_str()
        .unwrap_or("")
        .to_string()
}

// The extension's JSON return (thread-local buffer; valid until the
// next callback on this thread — the host copies first).
thread_local! {
    static OUT_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn out(s: &str) -> *const u8 {
    OUT_BUF.with(|b| {
        let mut b = b.borrow_mut();
        b.clear();
        b.extend_from_slice(s.as_bytes());
        b.push(0);
        b.as_ptr()
    })
}

/// The ABI's error convention: `{"error": "…"}`.
fn out_err(e: &str) -> *const u8 {
    out(&format!("{{\"error\":{}}}", json!(e)))
}

/// The ADR 0006 fault boundary (the reliable half — see the
/// [`PiCoreExtCallbacks`] docs for why it lives on the extension
/// side): runs the trampoline body under `catch_unwind`. A panic
/// marks the extension faulted (logged) and the call returns the
/// [`FAULT_MARKER`] error; a faulted extension refuses every further
/// call. The closure builds the final return (the string convention
/// applies as usual).
fn with_fault_boundary(st: &CoreState, what: &str, f: impl FnOnce() -> *const u8) -> *const u8 {
    if st.faulted.load(Ordering::Acquire) {
        return out_err(&format!(
            "{FAULT_MARKER}: the extension is faulted — skipped"
        ));
    }
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(payload) => {
            st.faulted.store(true, Ordering::Release);
            let msg = panic_message(&*payload);
            eprintln!(
                "[pi-ext] extension_error {what}: extension faulted: {msg} — skipped for the rest of the session"
            );
            out_err(&format!("{FAULT_MARKER}: {msg}"))
        }
    }
}

// =====================================================================
// the host→extension callbacks (the trampolines)
// =====================================================================

/// A fire-and-forget or decision event (the bridge's event/decision
/// lines, minus `id`). The subscribed gate mirrors the wire (the host
/// sends only subscribed events; the re-check is the protocol rule).
extern "C" fn cb_on_event(
    user_data: *mut c_void,
    name: *const u8,
    payload: *const u8,
) -> *const u8 {
    let Some(st) = state(user_data) else {
        return std::ptr::null();
    };
    let name = read_cstr(name);
    let payload_str = read_cstr(payload);
    let v: Value = serde_json::from_str(&payload_str).unwrap_or(Value::Null);
    let subscribed = |e: &str| st.events.iter().any(|x| x == e);
    if !subscribed(&name) {
        return std::ptr::null();
    }
    let ctx = st.ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
    with_fault_boundary(st, "on_event", || {
        let (outcome, updates) =
            dispatch::dispatch_event(&name, &v, &*st.ext, &st.pi, &ctx, &subscribed, &|e, m| {
                eprintln!("[pi-ext] extension_error: {e}: {m}")
            });
        // The live context view moves on the selection events.
        if updates.model.is_some() || updates.thinking_level.is_some() {
            let mut live = st.ctx.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(model) = updates.model {
                live.model = Some(model);
            }
            if let Some(level) = updates.thinking_level {
                live.thinking_level = Some(level);
            }
        }
        match outcome {
            dispatch::EventOutcome::FireAndForget => std::ptr::null(),
            dispatch::EventOutcome::Decision(data) => out(&data.to_string()),
        }
    })
}

/// Execute a registered tool (the bridge's `extension_tool_call`).
extern "C" fn cb_invoke_tool(
    user_data: *mut c_void,
    tool_name: *const u8,
    input: *const u8,
) -> *const u8 {
    let Some(st) = state(user_data) else {
        return out_err("extension state gone");
    };
    let name = read_cstr(tool_name);
    let input: Value = serde_json::from_str(&read_cstr(input)).unwrap_or_else(|_| json!({}));
    let ctx = st.ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
    with_fault_boundary(st, "invoke_tool", || {
        match st
            .rt
            .block_on(dispatch::run_registered_tool(&st.pi, &ctx, &name, input))
        {
            Ok(result) => out(&serde_json::to_string(&result).unwrap()),
            Err(e) => out_err(&e),
        }
    })
}

/// Execute a registered command (the bridge's `command`).
extern "C" fn cb_invoke_command(
    user_data: *mut c_void,
    name: *const u8,
    args: *const u8,
) -> *const u8 {
    let Some(st) = state(user_data) else {
        return out_err("extension state gone");
    };
    let name = read_cstr(name);
    let args = read_cstr(args);
    let ctx = st.ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
    with_fault_boundary(st, "invoke_command", || {
        match st
            .rt
            .block_on(dispatch::run_registered_command(&st.pi, &ctx, &name, &args))
        {
            Ok(Some(v)) => out(&v.to_string()),
            Ok(None) => out("null"),
            Err(e) => out_err(&e),
        }
    })
}

/// Dispatch a registered shortcut (the bridge's `shortcut`).
extern "C" fn cb_invoke_shortcut(user_data: *mut c_void, key: *const u8) -> *const u8 {
    let Some(st) = state(user_data) else {
        return out_err("extension state gone");
    };
    let key = read_cstr(key);
    let ctx = st.ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
    with_fault_boundary(st, "invoke_shortcut", || {
        match st
            .rt
            .block_on(dispatch::run_registered_shortcut(&st.pi, &ctx, &key))
        {
            Ok(()) => std::ptr::null(),
            Err(e) => out_err(&e),
        }
    })
}

/// Start a provider stream (the bridge's `provider_stream` — ack shape
/// in the return; the events follow via `provider_stream_next`).
extern "C" fn cb_provider_stream_open(user_data: *mut c_void, request: *const u8) -> *const u8 {
    let Some(st) = state(user_data) else {
        return out_err("extension state gone");
    };
    with_fault_boundary(st, "provider_stream_open", || {
        let req: Value = serde_json::from_str(&read_cstr(request)).unwrap_or(Value::Null);
        let stream_id = req
            .get("streamId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| st.next("stream"));
        let model: ModelRef = req
            .get("model")
            .cloned()
            .and_then(|m| serde_json::from_value(m).ok())
            .unwrap_or_else(|| ModelRef {
                provider: String::new(),
                id: String::new(),
                api: None,
                name: None,
            });
        let provider = match dispatch::find_provider_model(&st.pi, &model) {
            Ok(p) => p,
            Err(e) => return out_err(&e),
        };
        let messages: Vec<AgentMessage> = req
            .get("messages")
            .cloned()
            .and_then(|m| serde_json::from_value(m).ok())
            .unwrap_or_default();
        let options: ProviderStreamOptions = req
            .get("options")
            .cloned()
            .and_then(|o| serde_json::from_value(o).ok())
            .unwrap_or_default();
        let stream = Arc::clone(&provider.config.stream);
        let (tx, rx) = mpsc::unbounded_channel();
        st.streams.lock().unwrap_or_else(|e| e.into_inner()).insert(
            stream_id.clone(),
            CoreStreamState {
                rx,
                terminal: false,
            },
        );
        st.rt.spawn({
            let tx_outer = tx.clone();
            let model_outer = model.clone();
            let inner = st.rt.spawn(async move {
                let mut terminal = false;
                let mut emit = |ev: AssistantMessageEvent| {
                    if matches!(
                        ev,
                        AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
                    ) {
                        terminal = true;
                    }
                    let _ = tx.send(ev);
                };
                (stream)(model.clone(), messages, &options, &mut emit).await;
                if !terminal {
                    let _ = tx.send(dispatch::provider_error_event(
                        &model,
                        "provider stream ended without a terminal event",
                    ));
                }
            });
            async move {
                // A panicking producer must not kill the stream silently
                // (provider-plugin pattern): surface it as a typed error
                // event (the ABI's error convention).
                if let Err(e) = inner.await {
                    let msg = if e.is_panic() {
                        format!("the provider stream task panicked: {e}")
                    } else {
                        format!("the provider stream task failed: {e}")
                    };
                    let _ = tx_outer.send(dispatch::provider_error_event(&model_outer, &msg));
                }
            }
        });
        out(&json!({ "streamId": stream_id }).to_string())
    })
}

/// The next stream event, blocking per event (provider-plugin-ABI
/// `stream_next`); NULL once the stream has ended. A faulted
/// extension's streams are dead: NULL.
extern "C" fn cb_provider_stream_next(user_data: *mut c_void, stream_id: *const u8) -> *const u8 {
    let Some(st) = state(user_data) else {
        return std::ptr::null();
    };
    if st.faulted.load(Ordering::Acquire) {
        return std::ptr::null();
    }
    let id = read_cstr(stream_id);
    // Take the state out while the (blocking) recv runs: no other
    // thread can steal a message from a second receiver, and the lock
    // is never held across the block.
    let Some(mut s) = st
        .streams
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id)
    else {
        return std::ptr::null();
    };
    if s.terminal {
        st.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, s);
        return std::ptr::null();
    }
    let ev = match st.rt.block_on(s.rx.recv()) {
        Some(ev) => ev,
        None => {
            // The producer exited without a final event (a cancelled
            // task).
            s.terminal = true;
            st.streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, s);
            return std::ptr::null();
        }
    };
    if matches!(
        ev,
        AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
    ) {
        s.terminal = true;
    }
    st.streams
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, s);
    out(&serde_json::to_string(&ev).unwrap())
}

/// Free the stream state (idempotent; an aborted stream is dropped
/// with it).
extern "C" fn cb_provider_stream_close(user_data: *mut c_void, stream_id: *const u8) {
    let Some(st) = state(user_data) else {
        return;
    };
    let id = read_cstr(stream_id);
    st.streams
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
}

/// A TUI key for an open pane (the bridge's `pane_key`).
extern "C" fn cb_on_pane_key(user_data: *mut c_void, pane_id: *const u8, key: *const u8) {
    let Some(st) = state(user_data) else {
        return;
    };
    let id = read_cstr(pane_id);
    let Ok(k) = serde_json::from_str::<PaneKeyInput>(&read_cstr(key)) else {
        eprintln!("[pi-ext] pane_key with a malformed key ignored");
        return;
    };
    let waiter = st
        .panes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .and_then(|p| {
            p.waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
        });
    match waiter {
        Some(w) => {
            let _ = w.send(k);
        }
        None => eprintln!("[pi-ext] pane_key for unknown pane {id} ignored"),
    }
}

/// Release the extension state (idempotent — a second call is a
/// no-op; the host may call it best-effort).
extern "C" fn cb_shutdown(user_data: *mut c_void) {
    let ptr = STATE.swap(std::ptr::null_mut(), Ordering::AcqRel);
    if ptr.is_null() {
        return;
    }
    if !user_data.is_null() && ptr != user_data as *mut CoreState {
        eprintln!("[pi-ext] shutdown with a mismatched user_data — freeing the installed state");
    }
    // SAFETY: `ptr` is the Box pointer this library made; `swap()`
    // made this the unique owner. Dropping the runtime waits for the
    // worker threads; dropping the `pi` drops the transport.
    unsafe { drop(Box::from_raw(ptr)) };
    INITIALIZED.store(false, Ordering::SeqCst);
}

// =====================================================================
// the vtable transport (pi actions + UI)
// =====================================================================

/// The state back-pointer the transport patches in after the state
/// exists (`init_inner`). An `AtomicPtr` (Send + Sync) so transport
/// futures can cross threads while holding the slot.
fn state_of(slot: &AtomicPtr<CoreState>) -> Option<&'static CoreState> {
    let p = slot.load(Ordering::Acquire);
    if p.is_null() {
        return None;
    }
    // SAFETY: patched once in `init_inner` before any transport call;
    // the state outlives the transport (the state owns the `pi` that
    // owns the transport).
    Some(unsafe { &*p })
}

/// The `user_message`/`sendMessage` vtable payload: the content as
/// `text` + `images?`, plus the upstream options (camelCase — the host
/// reads them; absent fields keep the legacy plain-user-message
/// behavior).
fn options_payload(
    text: String,
    images: Option<Vec<ContentBlock>>,
    options: Option<&crate::pi::SendUserMessageOptions>,
) -> serde_json::Value {
    let mut v = serde_json::Map::new();
    v.insert("text".into(), json!(text));
    if let Some(i) = images {
        v.insert("images".into(), json!(i));
    }
    if let Some(o) = options {
        if let Some(d) = &o.deliver_as {
            v.insert("deliverAs".into(), json!(d));
        }
        if let Some(t) = o.trigger_turn {
            v.insert("triggerTurn".into(), json!(t));
        }
        if let Some(c) = &o.custom_type {
            v.insert("customType".into(), json!(c));
        }
        if let Some(d) = o.display {
            v.insert("display".into(), json!(d));
        }
        if let Some(e) = o.expand_prompt_templates {
            v.insert("expandPromptTemplates".into(), json!(e));
        }
    }
    serde_json::Value::Object(v)
}

/// The message content as `(text, images?)` (the vtable payload shape —
/// text blocks joined with a newline, the image blocks passed through).
fn content_of(content: crate::pi::MessageContent) -> (String, Option<Vec<ContentBlock>>) {
    match content {
        crate::pi::MessageContent::Text(t) => (t, None),
        crate::pi::MessageContent::Blocks(blocks) => {
            let text = blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let images: Vec<ContentBlock> = blocks
                .iter()
                .filter(|b| matches!(b, ContentBlock::Image { .. }))
                .cloned()
                .collect();
            (text, (!images.is_empty()).then_some(images))
        }
    }
}

/// The [`ExtensionTransport`] for the core target: the wire-
/// expressible actions cross as vtable calls with the same payloads as
/// the bridge lines they replace (`exec` crosses as a vtable call on
/// this surface; `set_label` has no surface — v0, like the process
/// target). Calls block (the host is in-process; dialog/pane timeouts
/// are enforced by the host — it is the side that blocks).
pub struct CoreTransport {
    slot: Arc<AtomicPtr<CoreState>>,
}

impl ExtensionTransport for CoreTransport {
    fn send_user_message(&self, content: MessageContent, options: Option<SendUserMessageOptions>) {
        let Some(st) = state_of(&self.slot) else {
            return;
        };
        // `user_message { text, images?, …options }` (F&F) — the core
        // enqueues the turn (steers when one is active); a
        // `customType` (upstream `sendMessage` shape) is a custom
        // message, `triggerTurn` additionally runs the agent on it.
        let (text, images) = content_of(content);
        let payload = options_payload(text, images, options.as_ref());
        let c = to_cstr(&serde_json::to_string(&payload).unwrap());
        // The vtable contract for the call's duration (the host copies strings during the call).
        (st.api.send_user_message)(ud(st), c.as_ptr());
    }

    fn send_message(&self, content: MessageContent, options: SendUserMessageOptions) {
        let Some(st) = state_of(&self.slot) else {
            return;
        };
        // Upstream `sendMessage`: the same vtable line as
        // `send_user_message` with the options (customType / triggerTurn
        // — the host persists a custom message and optionally enqueues
        // the custom-triggered run).
        let (text, images) = content_of(content);
        let payload = options_payload(text, images, Some(&options));
        let c = to_cstr(&serde_json::to_string(&payload).unwrap());
        // The vtable contract for the call's duration (the host copies strings during the call).
        (st.api.send_user_message)(ud(st), c.as_ptr());
    }

    fn get_active_tools(&self) -> Vec<String> {
        let Some(st) = state_of(&self.slot) else {
            return Vec::new();
        };
        // WP-1216 bug fix: the LIVE set from the host (the same source
        // the core's `merged_tool_defs` filters from) — the load-time
        // seed + the port's own `setActiveTools` calls cannot see tools
        // added after load (late MCP `direct` tools) or another
        // extension's set. NULL = the host has no live-set mechanism
        // (the local mirror stays the view — the v1 behavior).
        let r = (st.api.get_active_tools)(ud(st));
        if r.is_null() {
            return st
                .active_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
        }
        let s = read_cstr(r);
        let names: Vec<String> = serde_json::from_str(&s).unwrap_or_default();
        // The port's view tracks the host's live set.
        *st.active_tools.lock().unwrap_or_else(|e| e.into_inner()) = names.clone();
        names
    }

    fn set_active_tools(&self, names: &[String]) {
        let Some(st) = state_of(&self.slot) else {
            return;
        };
        let payload = json!(names);
        let c = to_cstr(&payload.to_string());
        // The vtable contract for the call's duration (the host copies strings during the call).
        (st.api.set_active_tools)(ud(st), c.as_ptr());
        // The port's view tracks its own set (the upstream round-trip).
        *st.active_tools.lock().unwrap_or_else(|e| e.into_inner()) = names.to_vec();
    }

    fn append_entry(&self, custom_type: &str, data: Value) {
        let Some(st) = state_of(&self.slot) else {
            return;
        };
        // The core is the source of truth: it fills id/parentId/
        // timestamp.
        let t = to_cstr(custom_type);
        let d = to_cstr(&data.to_string());
        // The vtable contract for the call's duration (the host copies strings during the call).
        (st.api.append_entry)(ud(st), t.as_ptr(), d.as_ptr());
    }

    fn set_session_name(&self, name: &str) {
        let Some(st) = state_of(&self.slot) else {
            return;
        };
        let c = to_cstr(name);
        // The vtable contract for the call's duration (the host copies strings during the call).
        (st.api.set_session_name)(ud(st), c.as_ptr());
    }

    fn set_label(&self, _entry_id: &str, _label: Option<&str>) {
        // No vtable surface for labels in v1 (the process target has
        // no wire line either — v0).
        eprintln!("[pi-ext] setLabel has no core vtable surface (v1)");
    }

    fn get_settings(&self) -> Value {
        Value::Object(Default::default())
    }

    fn set_thinking_level(&self, level: &str) {
        let Some(st) = state_of(&self.slot) else {
            return;
        };
        let c = to_cstr(level);
        // The vtable contract for the call's duration (the host copies strings during the call).
        (st.api.set_thinking_level)(ud(st), c.as_ptr());
    }

    fn set_model(&self, model: ModelRef) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            let Some(st) = state_of(&self.slot) else {
                return false;
            };
            let c = to_cstr(&serde_json::to_string(&model).unwrap());
            // The vtable contract for the call's duration (the host copies strings during the call).
            (st.api.set_model)(ud(st), c.as_ptr()) == 1
        })
    }

    fn exec(
        &self,
        command: &str,
        args: &[String],
    ) -> Pin<Box<dyn Future<Output = ExecResult> + Send + '_>> {
        let c = to_cstr(&json!({ "command": command, "args": args }).to_string());
        Box::pin(async move {
            let Some(st) = state_of(&self.slot) else {
                return ExecResult {
                    stdout: String::new(),
                    stderr: "extension state gone".into(),
                    code: 1,
                    killed: false,
                    truncated: false,
                };
            };
            // The vtable contract for the call's duration (the host copies strings during the call).
            let resp = (st.api.exec)(ud(st), c.as_ptr());
            let s = read_cstr(resp);
            let v: Value = serde_json::from_str(&s).unwrap_or(Value::Null);
            ExecResult {
                stdout: v
                    .get("stdout")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                stderr: v
                    .get("stderr")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                code: v.get("code").and_then(Value::as_i64).unwrap_or(1) as i32,
                killed: v.get("killed").and_then(Value::as_bool).unwrap_or(false),
                truncated: v.get("truncated").and_then(Value::as_bool).unwrap_or(false),
            }
        })
    }

    fn execute_tool(
        &self,
        name: &str,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = Result<AgentToolResult, String>> + Send + '_>> {
        let name = name.to_string();
        Box::pin(async move {
            let Some(st) = state_of(&self.slot) else {
                return Err("extension state gone".into());
            };
            let req = json!({ "toolCallId": st.next("tc"), "toolName": name, "input": args });
            let c = to_cstr(&serde_json::to_string(&req).unwrap());
            // The vtable contract for the call's duration (the host copies strings during the call).
            let resp = (st.api.execute_tool)(ud(st), c.as_ptr());
            let v: Value = serde_json::from_str(&read_cstr(resp)).unwrap_or(Value::Null);
            if let Some(e) = v.get("error").and_then(Value::as_str) {
                return Err(e.to_string());
            }
            serde_json::from_value(v)
                .map_err(|e| format!("execute_tool response is not an AgentToolResult: {e}"))
        })
    }

    fn cli_flag(&self, name: &str) -> Option<Option<Value>> {
        let st = state_of(&self.slot)?;
        let c = to_cstr(name);
        // The vtable contract for the call's duration (the host copies strings during the call).
        let resp = (st.api.get_flag)(ud(st), c.as_ptr());
        let s = read_cstr(resp);
        if s.is_empty() {
            return Some(None); // NULL = no CLI occurrence
        }
        Some(serde_json::from_str(&s).ok())
    }

    fn ui(&self) -> Arc<dyn ExtensionUI> {
        Arc::new(CoreUi {
            slot: Arc::clone(&self.slot),
        })
    }
}

/// The [`ExtensionUI`] for the core target: the dialogs round-trip as
/// `ui_request` calls (the host routes to the TUI or applies the
/// headless default — it is the side that blocks); the fire-and-forget
/// methods always call; the `custom` pane drives the host's
/// `pane_update`/`pane_close` + `on_pane_key` (the pane's capability
/// timeout is enforced **by the extension** — the host thread blocked
/// in the trampoline cannot time the pane out; the pane opens on the
/// component's first host call, the shared lazy-open semantics).
struct CoreUi {
    slot: Arc<AtomicPtr<CoreState>>,
}

impl CoreUi {
    fn st(&self) -> Option<&'static CoreState> {
        state_of(&self.slot)
    }

    /// A dialog round-trip (`None` = state gone / no answer — the
    /// upstream no-UI default applies at the call site).
    fn dialog(&self, st: &CoreState, req: &UiRequest) -> Option<Value> {
        let c = to_cstr(&serde_json::to_string(req).unwrap());
        // The vtable contract for the call's duration (the host copies strings during the call).
        let resp = (st.api.ui_request)(ud(st), c.as_ptr());
        if resp.is_null() {
            return None;
        }
        let s = read_cstr(resp);
        serde_json::from_str(&s).ok()
    }

    /// A fire-and-forget `ui_request` (the host drops it when
    /// unsupported — the bridge rule).
    fn fff(&self, st: &CoreState, req: &UiRequest) {
        let c = to_cstr(&serde_json::to_string(req).unwrap());
        // The vtable contract for the call's duration (the host copies strings during the call).
        let _ = (st.api.ui_request)(ud(st), c.as_ptr());
    }
}

impl ExtensionUI for CoreUi {
    fn select(
        &self,
        title: &str,
        options: &[String],
        opts: &UiDialogOptions,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        let slot = Arc::clone(&self.slot);
        let title = title.to_string();
        let options = options.to_vec();
        let timeout = opts.timeout_ms;
        Box::pin(async move {
            let Some(st) = state_of(&slot) else {
                return None;
            };
            let req = UiRequest::Select {
                id: st.next("d"),
                title,
                options,
                timeout,
            };
            let Some(r) = CoreUi { slot }.dialog(st, &req) else {
                return None;
            };
            if r.get("cancelled") == Some(&Value::Bool(true)) {
                None
            } else {
                r.get("value").and_then(Value::as_str).map(str::to_string)
            }
        })
    }

    fn confirm(
        &self,
        title: &str,
        message: &str,
        opts: &UiDialogOptions,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let slot = Arc::clone(&self.slot);
        let title = title.to_string();
        let message = message.to_string();
        let timeout = opts.timeout_ms;
        Box::pin(async move {
            let Some(st) = state_of(&slot) else {
                return false;
            };
            let req = UiRequest::Confirm {
                id: st.next("d"),
                title,
                message,
                timeout,
            };
            let Some(r) = CoreUi { slot }.dialog(st, &req) else {
                return false;
            };
            r.get("cancelled") != Some(&Value::Bool(true))
                && r.get("confirmed") == Some(&Value::Bool(true))
        })
    }

    fn input(
        &self,
        title: &str,
        placeholder: Option<&str>,
        opts: &UiDialogOptions,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        let slot = Arc::clone(&self.slot);
        let title = title.to_string();
        let placeholder = placeholder.map(str::to_string);
        let timeout = opts.timeout_ms;
        Box::pin(async move {
            let Some(st) = state_of(&slot) else {
                return None;
            };
            let req = UiRequest::Input {
                id: st.next("d"),
                title,
                placeholder,
                timeout,
            };
            let Some(r) = CoreUi { slot }.dialog(st, &req) else {
                return None;
            };
            if r.get("cancelled") == Some(&Value::Bool(true)) {
                None
            } else {
                r.get("value").and_then(Value::as_str).map(str::to_string)
            }
        })
    }

    fn editor(
        &self,
        title: &str,
        prefill: Option<&str>,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        let slot = Arc::clone(&self.slot);
        let title = title.to_string();
        let prefill = prefill.map(str::to_string);
        Box::pin(async move {
            let Some(st) = state_of(&slot) else {
                return None;
            };
            let req = UiRequest::Editor {
                id: st.next("d"),
                title,
                prefill,
            };
            let Some(r) = CoreUi { slot }.dialog(st, &req) else {
                return None;
            };
            if r.get("cancelled") == Some(&Value::Bool(true)) {
                None
            } else {
                r.get("value").and_then(Value::as_str).map(str::to_string)
            }
        })
    }

    fn notify(&self, message: &str, kind: Option<NotifyKind>) {
        let Some(st) = self.st() else {
            return;
        };
        let req = UiRequest::Notify {
            id: st.next("d"),
            message: message.to_string(),
            notify_type: kind.map(|k| k.as_str().to_string()),
        };
        self.fff(st, &req);
    }

    fn custom(
        &self,
        factory: crate::pi::PaneFactory,
        blocked: Option<PaneBlocked>,
    ) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + '_>> {
        let slot = Arc::clone(&self.slot);
        Box::pin(async move {
            // Set up the pane + spawn the component (synchronous — the
            // state reference must not cross an await, so each section
            // re-fetches it through the slot).
            let (id, mut done_rx, abort, factory_task, timeout) = {
                let Some(st) = state_of(&slot) else {
                    return None;
                };
                let id = st.next("p");
                let (done_tx, done_rx) = oneshot::channel::<Value>();
                st.panes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.clone(), dispatch::PaneState::new(blocked, done_tx));
                let pane = Pane::new(
                    Arc::new(CorePaneHost {
                        slot: Arc::clone(&slot),
                    }),
                    id.clone(),
                );
                // The factory's future IS the component's lifetime
                // (sidecar: the factory builds the component, the host
                // drives it; here the component drives itself through
                // the `Pane` handle). The pane opens lazily on the
                // component's first host call (the shared lazy-open
                // semantics); the pane's capability timeout is
                // enforced by the extension below (the host thread
                // blocked in the trampoline cannot time the pane out —
                // unlike the dialogs, the pane's lifetime is
                // extension-side).
                let factory_task = st.rt.spawn(async move {
                    let _ = factory(pane).await;
                });
                (
                    id,
                    done_rx,
                    factory_task.abort_handle(),
                    factory_task,
                    st.pane_timeout_ms,
                )
            };
            // The pane ends with `done(result)` (the result is stored
            // extension-side), a factory return/panic, or the
            // capability timeout (the stdio target's fixed behavior:
            // resolve to the upstream default + close an opened pane).
            let result: Option<Value> = tokio::select! {
                _ = &mut done_rx => {
                    // done fired: `CorePaneHost::done` closed the pane
                    // and stored the result before resolving.
                    state_of(&slot).and_then(|st| st.pane_result(&id))
                }
                t = factory_task => {
                    let Some(st) = state_of(&slot) else {
                        return None;
                    };
                    match t {
                        Ok(_) => {
                            // The component's future completed: if
                            // done fired a moment before the return,
                            // its result wins (close already emitted
                            // by done).
                            let r = st.pane_result(&id);
                            st.close_pane_once(&id);
                            r
                        }
                        Err(je) if je.is_panic() => {
                            // done had already ended the pane (a
                            // post-done panic): the done result wins —
                            // no error.
                            let r = st.pane_result(&id);
                            if r.is_none() {
                                // A tokio `JoinError` carries no panic
                                // payload (the task boundary swallows
                                // it): the generic message — there is
                                // no process-global panic hook on this
                                // target by design.
                                eprintln!(
                                    "[pi-ext] extension_error ui.custom: pane factory panicked"
                                );
                            }
                            st.close_pane_once(&id);
                            r
                        }
                        Err(_) => None, // cancelled: nothing left to close
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(timeout)) => {
                    // done may have won the same instant: its result
                    // wins (no timeout log for it).
                    let Some(st) = state_of(&slot) else {
                        return None;
                    };
                    let r = st.pane_result(&id);
                    if r.is_none() {
                        eprintln!("[pi-ext] pane {id} resolved to the timeout default");
                    }
                    st.close_pane_once(&id);
                    r
                }
            };
            // No-op when the task already finished (done / panic /
            // return); kills a task lingering after done.
            abort.abort();
            state_of(&slot).map(|st| {
                st.panes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
            });
            result
        })
    }

    fn set_status(&self, key: &str, text: Option<&str>) {
        let Some(st) = self.st() else {
            return;
        };
        let req = UiRequest::SetStatus {
            id: st.next("d"),
            status_key: key.to_string(),
            status_text: text.map(str::to_string),
        };
        self.fff(st, &req);
    }

    fn set_widget(&self, key: &str, lines: Option<&[String]>) {
        let Some(st) = self.st() else {
            return;
        };
        let req = UiRequest::SetWidget {
            id: st.next("d"),
            widget_key: key.to_string(),
            widget_lines: lines.map(|l| l.to_vec()),
            widget_placement: None,
        };
        self.fff(st, &req);
    }

    fn set_title(&self, title: &str) {
        let Some(st) = self.st() else {
            return;
        };
        let req = UiRequest::SetTitle {
            id: st.next("d"),
            title: title.to_string(),
        };
        self.fff(st, &req);
    }

    fn set_editor_text(&self, text: &str) {
        let Some(st) = self.st() else {
            return;
        };
        let req = UiRequest::SetEditorText {
            id: st.next("d"),
            text: text.to_string(),
        };
        self.fff(st, &req);
    }
}

/// The [`PaneHost`] for the core target: `pane_update`/`pane_close`
/// out, `on_pane_key` in. The pane's open/close/end semantics are the
/// shared dispatch-core ones ([`dispatch::PaneState`]): the pane opens
/// on the component's **first host call** — `update` *or* `next_key`
/// (stdio semantics). A fresh open is signaled with the first
/// `pane_update` (the host opens lazily on the first update; the core
/// vtable has no `pane_open` slot), carrying the `custom`-negotiated
/// `blocked`.
struct CorePaneHost {
    slot: Arc<AtomicPtr<CoreState>>,
}

impl PaneHost for CorePaneHost {
    fn update(&self, id: &str, desc: &PaneDescriptor) {
        let Some(st) = state_of(&self.slot) else {
            return;
        };
        // The shared lazy-open: a first host call opens the pane.
        let fresh = {
            let panes = st.panes.lock().unwrap_or_else(|e| e.into_inner());
            match panes.get(id) {
                Some(p) => p.open(),
                None => return, // pane gone (done/cancelled): no-op
            }
        };
        // The fresh open's signal carries the `custom`-negotiated
        // `blocked` (the core vtable has no `pane_open` slot — the
        // first `pane_update` is the open the host tracks).
        let mut out = desc.clone();
        if fresh && out.blocked.is_none() {
            let blocked = st
                .panes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .and_then(|p| p.blocked.clone());
            out.blocked = blocked;
        }
        let id_c = to_cstr(id);
        let desc_c = to_cstr(&serde_json::to_string(&out).unwrap());
        // The vtable contract for the call's duration (the host copies strings during the call).
        (st.api.pane_update)(ud(st), id_c.as_ptr(), desc_c.as_ptr());
    }

    fn next_key(
        &self,
        id: &str,
    ) -> Pin<Box<dyn Future<Output = Option<PaneKeyInput>> + Send + '_>> {
        let slot = Arc::clone(&self.slot);
        let id = id.to_string();
        Box::pin(async move {
            // The shared lazy-open: `next_key` is a host call — a first
            // `next_key` opens the pane (stdio semantics; the old
            // core-only "pane gone" no-op is the transport divergence
            // the shared `PaneState` removes). The open is signaled
            // with the first `pane_update` (the host opens lazily on
            // the first update), so the host has a pane to pump keys
            // into.
            let Some(st) = state_of(&slot) else {
                return None;
            };
            let open_signal = {
                let panes = st.panes.lock().unwrap_or_else(|e| e.into_inner());
                match panes.get(&id) {
                    Some(p) => p.open().then(|| PaneDescriptor {
                        blocked: p.blocked.clone(),
                        ..Default::default()
                    }),
                    None => return None, // pane gone (done/cancelled)
                }
            };
            if let Some(d) = open_signal {
                let id_c = to_cstr(&id);
                let desc_c = to_cstr(&serde_json::to_string(&d).unwrap());
                // The vtable contract for the call's duration (the host copies strings during the call).
                (st.api.pane_update)(ud(st), id_c.as_ptr(), desc_c.as_ptr());
            }
            // Register the waiter (synchronous — the state reference
            // must not cross the await).
            let rx = {
                let panes = st.panes.lock().unwrap_or_else(|e| e.into_inner());
                let Some(p) = panes.get(&id) else {
                    return None;
                };
                let (tx, rx) = oneshot::channel::<PaneKeyInput>();
                p.waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(tx);
                rx
            };
            rx.await.ok()
        })
    }

    fn done(&self, id: &str, result: Value) {
        let Some(st) = state_of(&self.slot) else {
            return;
        };
        let tx = {
            let panes = st.panes.lock().unwrap_or_else(|e| e.into_inner());
            let Some(p) = panes.get(id) else {
                return; // pane already ended (done/removed): no-op
            };
            let Some(tx) = p.done.lock().unwrap_or_else(|e| e.into_inner()).take() else {
                return; // second `done`: no-op
            };
            // Remember the result before resolving, so the select can
            // read it even if the factory task finishes at the same
            // instant.
            *p.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(result.clone());
            tx
        };
        // The component ended the pane: `pane_close` (the host drops
        // the pane) before resolving the local promise.
        st.close_pane_once(id);
        let _ = tx.send(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi::{Tool, ToolCallEvent, ToolCallEventResult, ToolContext};

    extern "C" fn void2(_a: *mut c_void, _b: *const u8) {}
    extern "C" fn void3(_a: *mut c_void, _b: *const u8, _c: *const u8) {}
    extern "C" fn nul(_a: *mut c_void, _b: *const u8) -> *const u8 {
        std::ptr::null()
    }
    extern "C" fn nul1(_a: *mut c_void) -> *const u8 {
        std::ptr::null()
    }
    extern "C" fn nul3(_a: *mut c_void, _b: *const u8, _c: *const u8) -> *const u8 {
        std::ptr::null()
    }
    extern "C" fn one(_a: *mut c_void, _b: *const u8) -> i32 {
        1
    }
    extern "C" fn install_cb(_a: *mut c_void, _b: *const PiCoreExtCallbacks) {}

    fn api(version: u32) -> PiCoreApi {
        PiCoreApi {
            abi_version: version,
            initial_ctx: std::ptr::null(),
            register_tool: void2,
            on: void2,
            register_command: void2,
            register_shortcut: void2,
            register_flag: void2,
            register_provider: void2,
            register_mcp_server: nul3,
            install_callbacks: install_cb,
            get_flag: nul,
            ui_request: nul,
            send_user_message: void2,
            append_entry: void3,
            set_session_name: void2,
            set_model: one,
            set_thinking_level: void2,
            execute_tool: nul,
            exec: nul,
            set_active_tools: void2,
            pane_update: void3,
            pane_close: void2,
            get_active_tools: nul1,
        }
    }

    struct PanickingInit;
    impl Extension for PanickingInit {
        fn init(&mut self, _pi: &mut Pi) {
            panic!("init panic")
        }
    }

    struct Good;
    impl Extension for Good {
        fn events(&self) -> Vec<&'static str> {
            vec!["tool_call"]
        }
        fn init(&mut self, pi: &mut Pi) {
            pi.register_tool(Tool::new(
                "t",
                "d",
                json!({"type": "object"}),
                |_: Value, _ctx: &ToolContext| Box::pin(async { Ok(AgentToolResult::text("ok")) }),
            ));
        }
        fn on_tool_call(
            &self,
            _pi: &Pi,

            _e: &ToolCallEvent,
            _c: &ExtensionContext,
        ) -> Option<ToolCallEventResult> {
            None
        }
    }

    /// One successful init per test binary (the per-library statics
    /// are process-wide) — this test owns the whole init lifecycle:
    /// version mismatch → panic → success → already initialized.
    #[test]
    fn init_lifecycle_is_clean() {
        // The OS thread count (Linux — the CI dlopen gate platform);
        // `None` off-Linux disables the leak assertion.
        fn thread_count() -> Option<usize> {
            std::fs::read_dir("/proc/self/task").ok().map(|d| d.count())
        }
        // The minimum count over a short window: a leaked runtime is in
        // **every** sample, a passing test thread (the other tests in
        // this binary are fast microtests) is in none — the minimum is
        // the noise-free baseline.
        fn min_threads() -> Option<usize> {
            let mut min: Option<usize> = None;
            for _ in 0..20 {
                if let Some(c) = thread_count() {
                    min = Some(min.map_or(c, |m| m.min(c)));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            min
        }
        // A version mismatch fails before touching any state.
        // SAFETY: the test vtables are valid for the init calls.
        assert_eq!(
            unsafe { init::<PanickingInit>(&api(999), PanickingInit) },
            1
        );
        assert_eq!(
            unsafe { init::<Good>(&api(PI_EXT_CORE_API_VERSION + 1), Good) },
            1
        );
        // A panicking `init`: caught, clean failure, no state
        // installed (a later init can still succeed) — and no leaked
        // runtime threads (the partially-created state, incl. its
        // tokio runtime, is torn down before the failure propagates:
        // `Runtime::drop` blocks until the worker threads exit).
        let before = min_threads();
        assert_eq!(
            unsafe { init::<PanickingInit>(&api(PI_EXT_CORE_API_VERSION), PanickingInit) },
            1
        );
        let after = min_threads();
        if let (Some(before), Some(after)) = (before, after) {
            assert!(
                after <= before + 1,
                "a panicking init leaked runtime threads (min {after}, baseline {before})"
            );
        }
        // A good init: success.
        assert_eq!(
            unsafe { init::<Good>(&api(PI_EXT_CORE_API_VERSION), Good) },
            0
        );
        // A second init on the same library: a clean failure.
        assert_eq!(
            unsafe { init::<Good>(&api(PI_EXT_CORE_API_VERSION), Good) },
            1
        );
        // NULL api: a clean failure (the version check is never
        // reached).
        assert_eq!(unsafe { init::<Good>(std::ptr::null(), Good) }, 1);
    }
}
