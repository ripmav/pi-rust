//! The dlopen test host for the `permission-gate` core extension
//! (WP-1212, ADR 0005) — the same e2e scenarios as the unmodified TS
//! original, through the WP-1206 core-target ABI: the host `dlopen`s
//! the `permission-gate` cdylib, builds the [`PiCoreApi`] vtable and
//! drives the `tool_call` decision with the original's dangerous
//! commands.
//!
//! The UI seam is scripted the way the real core drives it
//! (`src/coreext.rs`): a `ui_request` for a dialog method is ANSWERED
//! with an `extension_ui_response` — the TUI's answer
//! (`value: "Yes" | "No"`), a dismissal (`cancelled: true`), or the
//! headless default; the host blocks on the answer exactly like
//! `CoreExtHost` (the seam the WP-1211 mixed-session e2e runs
//! through). Two init cycles cover both seeds: first
//! `hasUi: false` (the headless default — the original's
//! `bridge_scenario_end_to_end` half), then `hasUi: true` (the dialog
//! half — confirm proceeds, cancel blocks with `Blocked by user`).
//!
//! The A/B baseline (the unmodified TS original) stays
//! `tests/extension_bridge.rs`' `bridge_scenario_end_to_end` (the
//! `sudo true` step, through the sidecar) — untouched by this WP. The
//! in-core e2e (loading through the real core) is
//! `tests/core_ext.rs`' `permission_gate_*` tests.

use libloading::{Library, Symbol};
use pi_ext::core::{PiCoreApi, PiCoreExtCallbacks, PI_EXT_CORE_API_VERSION};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::ffi::{c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::Mutex;

type InitFn = unsafe extern "C" fn(*const PiCoreApi) -> i32;

// =====================================================================
// host state (what the vtable functions record)
// =====================================================================

static HOST: Host = Host {
    events: Mutex::new(Vec::new()),
    callbacks: Mutex::new(None),
    user_data: AtomicPtr::new(std::ptr::null_mut()),
    ui_requests: Mutex::new(Vec::new()),
    ui_answer: Mutex::new(None),
};

struct Host {
    /// The `on(event)` subscriptions (registration order).
    events: Mutex<Vec<String>>,
    callbacks: Mutex<Option<PiCoreExtCallbacks>>,
    /// The extension state pointer the callbacks were installed with.
    user_data: AtomicPtr<c_void>,
    /// Every `ui_request` the extension sent (verbatim).
    ui_requests: Mutex<Vec<Value>>,
    /// The scripted answer for the NEXT dialog request: the
    /// `extension_ui_response` extras (`{"value": …}` /
    /// `{"cancelled": true}`); `None` = no scripted answer.
    ui_answer: Mutex<Option<Value>>,
}

/// Read a NUL-terminated UTF-8 string from the extension.
fn read(p: *const u8) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the vtable contract — the extension copies strings for
    // the duration of the call.
    unsafe { CStr::from_ptr(p as *const _) }
        .to_str()
        .unwrap_or("")
        .to_string()
}

/// A NUL-terminated C string whose `as_ptr()` yields the vtable's
/// `*const u8` byte-pointer type (portable across `c_char` variants).
struct Cstr8(CString);
impl Cstr8 {
    fn as_ptr(&self) -> *const u8 {
        // The cast is a no-op where `c_char` is already `u8` (aarch64).
        #[allow(clippy::unnecessary_cast)]
        {
            self.0.as_ptr() as *const u8
        }
    }
}

fn cstr(s: &str) -> Cstr8 {
    Cstr8(CString::new(s).unwrap_or_else(|_| CString::new("").unwrap()))
}

// =====================================================================
// the host vtable
// =====================================================================

extern "C" fn h_on(_ud: *mut c_void, name: *const u8) {
    HOST.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(read(name));
}

extern "C" fn h_install_callbacks(ud: *mut c_void, cbs: *const PiCoreExtCallbacks) {
    // SAFETY: the extension keeps the table valid (a static in the
    // cdylib).
    *HOST.callbacks.lock().unwrap_or_else(|e| e.into_inner()) = Some(unsafe { *cbs });
    HOST.user_data.store(ud, Ordering::Release);
}

// The thread-local answer buffer: the returned string is valid until
// the next vtable call on THIS thread (the vtable ownership
// convention).
thread_local! {
    static UI_RESP: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// A `ui_request` (the WP-1210 seam, scripted): dialog methods are
/// answered with the scripted `extension_ui_response` (the real host
/// blocks on the TUI answer the same way — the extension sees only the
/// answer); no scripted answer or a fire-and-forget method → NULL
/// (the no-UI vtable answer, the same as `CoreHost::ui_request`'s
/// default for non-dialogs / a host with no UI).
extern "C" fn h_ui_request(_ud: *mut c_void, payload: *const u8) -> *const u8 {
    let req: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    let is_dialog = matches!(
        req.get("method").and_then(Value::as_str),
        Some("select" | "confirm" | "input" | "editor")
    );
    let answer: Option<Value> = {
        let mut ui = HOST.ui_requests.lock().unwrap_or_else(|e| e.into_inner());
        ui.push(req.clone());
        drop(ui);
        if !is_dialog {
            return std::ptr::null();
        }
        HOST.ui_answer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    };
    let Some(extras) = answer else {
        return std::ptr::null();
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let mut resp = json!({ "type": "extension_ui_response", "id": id });
    if let Some(obj) = extras.as_object() {
        for (k, v) in obj {
            resp[k] = v.clone();
        }
    }
    UI_RESP.with(|b| {
        let mut b = b.borrow_mut();
        b.clear();
        b.extend_from_slice(resp.to_string().as_bytes());
        b.push(0);
        b.as_ptr()
    })
}

// No-op slots — `permission-gate` never calls these; a call is a host bug.
extern "C" fn h_register_tool(_ud: *mut c_void, _payload: *const u8) {}
extern "C" fn h_register_command(_ud: *mut c_void, _payload: *const u8) {}
extern "C" fn h_register_shortcut(_ud: *mut c_void, _payload: *const u8) {}
extern "C" fn h_register_flag(_ud: *mut c_void, _payload: *const u8) {}
extern "C" fn h_register_provider(_ud: *mut c_void, _payload: *const u8) {}
extern "C" fn h_register_mcp_server(
    _ud: *mut c_void,
    _name: *const u8,
    _config: *const u8,
) -> *const u8 {
    std::ptr::null() // hosted
}
extern "C" fn h_get_flag(_ud: *mut c_void, _name: *const u8) -> *const u8 {
    std::ptr::null() // no CLI occurrence
}
extern "C" fn h_send_user_message(_ud: *mut c_void, _payload: *const u8) {}
extern "C" fn h_append_entry(_ud: *mut c_void, _custom_type: *const u8, _data: *const u8) {}
extern "C" fn h_set_session_name(_ud: *mut c_void, _name: *const u8) {}
extern "C" fn h_set_model(_ud: *mut c_void, _payload: *const u8) -> i32 {
    1
}
extern "C" fn h_set_thinking_level(_ud: *mut c_void, _level: *const u8) {}
extern "C" fn h_execute_tool(_ud: *mut c_void, _payload: *const u8) -> *const u8 {
    std::ptr::null()
}
extern "C" fn h_exec(_ud: *mut c_void, _payload: *const u8) -> *const u8 {
    std::ptr::null()
}
extern "C" fn h_set_active_tools(_ud: *mut c_void, _payload: *const u8) {}
extern "C" fn h_pane_update(_ud: *mut c_void, _pane_id: *const u8, _desc: *const u8) {}
extern "C" fn h_pane_close(_ud: *mut c_void, _pane_id: *const u8) {}
extern "C" fn h_get_active_tools(_ud: *mut c_void) -> *const u8 {
    std::ptr::null() // no live-set mechanism (the port keeps its mirror)
}
fn vtable(seed: &str) -> (PiCoreApi, Cstr8) {
    let seed_c = cstr(seed);
    (
        PiCoreApi {
            abi_version: PI_EXT_CORE_API_VERSION,
            initial_ctx: seed_c.as_ptr(),
            register_tool: h_register_tool,
            on: h_on,
            register_command: h_register_command,
            register_shortcut: h_register_shortcut,
            register_flag: h_register_flag,
            register_provider: h_register_provider,
            register_mcp_server: h_register_mcp_server,
            install_callbacks: h_install_callbacks,
            get_flag: h_get_flag,
            ui_request: h_ui_request,
            send_user_message: h_send_user_message,
            append_entry: h_append_entry,
            set_session_name: h_set_session_name,
            set_model: h_set_model,
            set_thinking_level: h_set_thinking_level,
            execute_tool: h_execute_tool,
            exec: h_exec,
            set_active_tools: h_set_active_tools,
            pane_update: h_pane_update,
            pane_close: h_pane_close,
            get_active_tools: h_get_active_tools,
        },
        seed_c,
    )
}

/// The permission-gate cdylib, next to the test binary (or one
/// directory up — the `deps/` layout); built via cargo when `cargo
/// test` did not build it.
fn dylib_path() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    // Cargo names the cdylib after the crate with DASHES AS UNDERSCORES
    // (`libpermission_gate.<ext>` — the crate is `permission-gate`).
    let name = if cfg!(target_os = "macos") {
        "libpermission_gate.dylib"
    } else if cfg!(windows) {
        "permission_gate.dll"
    } else {
        "libpermission_gate.so"
    };
    let mut candidates = Vec::new();
    if let Some(dir) = exe.parent() {
        candidates.push(dir.join(name));
        if let Some(upper) = dir.parent() {
            candidates.push(upper.join(name));
        }
    }
    for c in &candidates {
        if c.exists() {
            return c.clone();
        }
    }
    let status = std::process::Command::new("cargo")
        .args(["build", "-p", "permission-gate"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("cargo build of the permission-gate cdylib");
    assert!(
        status.success(),
        "cargo build of the permission-gate cdylib failed"
    );
    for c in &candidates {
        if c.exists() {
            return c.clone();
        }
    }
    panic!("permission-gate cdylib not found after build: {candidates:?}");
}

/// One init → drive → shutdown cycle (the cdylib is process-global:
/// the state is released by `shutdown`, a fresh `user_data` re-inits).
fn drive_cycle(lib: &Library, seed: &str, scenarios: impl FnOnce()) {
    let entry: Symbol<InitFn> =
        unsafe { lib.get(b"pi_ext_core_init_v2\0") }.expect("the ABI entry symbol");
    let init = *entry;
    let (api, seed_c) = vtable(seed);
    assert_eq!(unsafe { init(&api) }, 0, "init must succeed");
    let _ = seed_c; // keep the string alive (it outlives the call)
    let cbs = HOST
        .callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .expect("install_callbacks");
    let ud = HOST.user_data.load(Ordering::Acquire);
    assert!(!ud.is_null());
    scenarios();
    // Teardown (idempotent).
    (cbs.shutdown)(ud);
    (cbs.shutdown)(ud);
}

/// One `tool_call` decision: the wire line shape the core sends
/// (`bridge.rs`: `{ event: { type, toolCallId, toolName, input } }`)
/// → the `data` the combined decision carries (`{ result, input }`).
fn tool_call_decision(
    cbs: &PiCoreExtCallbacks,
    ud: *mut c_void,
    tool: &str,
    command: &str,
) -> Value {
    let line = json!({ "event": {
        "type": "tool_call",
        "toolCallId": "tc_1",
        "toolName": tool,
        "input": { "command": command }
    }});
    let r = (cbs.on_event)(
        ud,
        cstr("tool_call").as_ptr(),
        cstr(&line.to_string()).as_ptr(),
    );
    assert!(!r.is_null(), "a subscribed tool_call decision must answer");
    serde_json::from_str(&read(r)).unwrap_or_else(|e| panic!("decision is not JSON: {e}"))
}

#[test]
fn dlopen_host_drives_the_permission_gate_extension() {
    let path = dylib_path();
    let lib = unsafe { Library::new(&path) }.unwrap_or_else(|e| panic!("dlopen {path:?}: {e}"));

    // =================================================================
    // Cycle 1 — HEADLESS (`hasUi` false, the seed the core sends in
    // non-TUI mode): the headless-safe default (the original's
    // `bridge_scenario_end_to_end` half).
    // =================================================================
    HOST.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    HOST.ui_requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    drive_cycle(
        &lib,
        &json!({ "mode": "print", "cwd": "/tmp/pg" }).to_string(),
        || {
            let cbs = HOST
                .callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .expect("install_callbacks");
            let ud = HOST.user_data.load(Ordering::Acquire);

            // The subscription parity: `tool_call` only (the original's
            // `pi.on("tool_call", …)`), no tools registered.
            let events = HOST.events.lock().unwrap().clone();
            assert_eq!(events, vec!["tool_call".to_string()]);

            // The original scenario's command: `sudo true` is blocked with
            // the original's EXACT no-UI reason, and the decision payload
            // is the wire `tool_call` shape (`result` + the input echoed
            // unchanged — the port never mutates it).
            let data = tool_call_decision(&cbs, ud, "bash", "sudo true");
            assert_eq!(
                data,
                json!({
                    "result": {
                        "block": true,
                        "reason": "Dangerous command blocked (no UI for confirmation)"
                    },
                    "input": { "command": "sudo true" }
                })
            );

            // The other patterns take the same headless path.
            for cmd in [
                "rm -rf /",
                "chmod 777 file",
                "chown 777 x",
                "rm --recursive d",
            ] {
                let data = tool_call_decision(&cbs, ud, "bash", cmd);
                assert_eq!(
                    data["result"]["reason"], "Dangerous command blocked (no UI for confirmation)",
                    "{cmd:?}"
                );
            }

            // Pass-throughs: a non-bash tool and a safe bash command get
            // NO decision (`result: null`) — never a block.
            let data = tool_call_decision(&cbs, ud, "write", "sudo true");
            assert_eq!(data["result"], json!(null));
            for cmd in ["echo ok", "rm file", "chmod 644 x", "sudoer --help"] {
                let data = tool_call_decision(&cbs, ud, "bash", cmd);
                assert_eq!(data["result"], json!(null), "{cmd:?}");
            }

            // Headless: the dialog is never even attempted (the original
            // checks `ctx.hasUI` before `ui.select`).
            assert!(HOST.ui_requests.lock().unwrap().is_empty());
        },
    );

    // =================================================================
    // Cycle 2 — TUI (`hasUi` true): the dialog half. The scripted
    // answer stands in for the TUI user (the same seam the real core
    // drives — `CoreExtHost::ui_request` blocks on the TUI answer,
    // then the extension sees it as the `extension_ui_response`).
    // =================================================================
    HOST.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    HOST.ui_requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    drive_cycle(
        &lib,
        &json!({ "mode": "tui", "hasUi": true, "cwd": "/tmp/pg" }).to_string(),
        || {
            let cbs = HOST
                .callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .expect("install_callbacks");
            let ud = HOST.user_data.load(Ordering::Acquire);

            // The user CONFIRMS (`value: "Yes"`): no block — the tool
            // proceeds — and the prompt is the original's, byte for byte
            // (title + the `["Yes", "No"]` options).
            *HOST.ui_answer.lock().unwrap() = Some(json!({ "value": "Yes" }));
            let data = tool_call_decision(&cbs, ud, "bash", "rm -rf /");
            assert_eq!(
                data["result"],
                json!(null),
                "a confirmed command must not block"
            );
            let reqs = HOST.ui_requests.lock().unwrap().clone();
            assert_eq!(
                reqs.len(),
                1,
                "exactly one ui.select for the confirmed command"
            );
            assert_eq!(reqs[0]["method"], "select");
            assert_eq!(
                reqs[0]["title"],
                "\u{26A0}\u{FE0F} Dangerous command:\n\n  rm -rf /\n\nAllow?"
            );
            assert_eq!(reqs[0]["options"], json!(["Yes", "No"]));

            // The user ANSWERS `No`: blocked with the original's
            // `Blocked by user`.
            *HOST.ui_answer.lock().unwrap() = Some(json!({ "value": "No" }));
            let data = tool_call_decision(&cbs, ud, "bash", "sudo true");
            assert_eq!(data["result"]["block"], json!(true));
            assert_eq!(data["result"]["reason"], "Blocked by user");

            // The dialog is DISMISSED (the TUI sends `cancelled: true` on
            // Escape / the deadline): `choice !== "Yes"` → `Blocked by
            // user` (upstream mapping, the host's no-answer default lands
            // on the same branch).
            *HOST.ui_answer.lock().unwrap() = Some(json!({ "cancelled": true }));
            let data = tool_call_decision(&cbs, ud, "bash", "chmod 777 file");
            assert_eq!(data["result"]["block"], json!(true));
            assert_eq!(data["result"]["reason"], "Blocked by user");

            // A SAFE command in TUI mode: no dialog, no block.
            let before = HOST.ui_requests.lock().unwrap().len();
            let data = tool_call_decision(&cbs, ud, "bash", "echo ok");
            assert_eq!(data["result"], json!(null));
            assert_eq!(HOST.ui_requests.lock().unwrap().len(), before);
        },
    );
}
