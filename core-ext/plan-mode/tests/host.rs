//! The dlopen test host for the `plan-mode` core extension (WP-1216,
//! ADR 0005) — the deep-API surface through the WP-1206 core-target
//! ABI: the host `dlopen`s the `plan-mode` cdylib, builds the
//! [`PiCoreApi`] vtable and drives the full lifecycle — the
//! `--plan` flag + `session_start` restore (fresh, resume re-scan),
//! the `tool_call` bash allowlist, the `before_agent_start`
//! injections (user + the custom-triggered run's skip), the
//! `context_with_system` filter, the `turn_end`/`agent_end` progress
//! tracking, the `agent_end` select/editor dialogs (scripted the way
//! the real core drives them — `CoreExtHost` blocks on the
//! `extension_ui_response`), and the `setActiveTools` /
//! `appendEntry` / `sendMessage` (`customType`/`triggerTurn`/
//! `deliverAs`) seams.
//!
//! Three init cycles:
//! 1. TUI + `--plan` (fresh session): the full plan → select
//!    "Execute" → `[DONE:n]` tracking → `plan-complete` flow;
//! 2. TUI (resume): the `plan-mode` entry restore + the
//!    post-`plan-mode-execute` completion re-scan;
//! 3. TUI (resumed plan mode, new plan): the "Refine the plan"
//!    editor path;
//! 4. TUI + `--plan` (live `get_active_tools`, the v2 slot): a late
//!    MCP `direct` tool joins the host's live set after load — the
//!    plan-mode snapshot captures it, and the restore returns it
//!    (the stale-snapshot bug fix).
//!
//! The in-core e2e (loading through the real core, the
//! `set_active_tools` host target for real, the `session_start`
//! `entries` seam) is `tests/core_ext.rs`' `plan_mode_*` tests.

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
    commands: Mutex::new(Vec::new()),
    shortcuts: Mutex::new(Vec::new()),
    flags: Mutex::new(Vec::new()),
    callbacks: Mutex::new(None),
    user_data: AtomicPtr::new(std::ptr::null_mut()),
    ui_requests: Mutex::new(Vec::new()),
    ui_answers: Mutex::new(Vec::new()),
    sent_messages: Mutex::new(Vec::new()),
    appended_entries: Mutex::new(Vec::new()),
    active_tools_sets: Mutex::new(Vec::new()),
    live_tools: Mutex::new(Vec::new()),
    flag_values: Mutex::new(std::collections::BTreeMap::new()),
};

struct Host {
    /// The `on(event)` subscriptions (registration order).
    events: Mutex<Vec<String>>,
    /// The `register_command` payloads (name + description).
    commands: Mutex<Vec<Value>>,
    /// The `register_shortcut` payloads (key + description).
    shortcuts: Mutex<Vec<Value>>,
    /// The `register_flag` payloads.
    flags: Mutex<Vec<Value>>,
    callbacks: Mutex<Option<PiCoreExtCallbacks>>,
    user_data: AtomicPtr<c_void>,
    /// Every `ui_request` the extension sent (verbatim).
    ui_requests: Mutex<Vec<Value>>,
    /// The scripted dialog answers (FIFO — one per dialog, in order).
    ui_answers: Mutex<Vec<Value>>,
    /// Every `send_user_message`/`send_message` payload (verbatim).
    sent_messages: Mutex<Vec<Value>>,
    /// Every `append_entry` (`(customType, data)`).
    appended_entries: Mutex<Vec<(String, Value)>>,
    /// Every `set_active_tools` payload (the names array).
    active_tools_sets: Mutex<Vec<Value>>,
    /// The host's LIVE active tool set (the v2 `get_active_tools` slot
    /// reads it — the core's `merged_tool_defs` names; a test mutates it
    /// to simulate tools added after load, e.g. late MCP `direct` tools).
    live_tools: Mutex<Vec<String>>,
    /// The scripted `get_flag` values (per cycle).
    flag_values: Mutex<std::collections::BTreeMap<String, Value>>,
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

/// The UI request without the host-allocated `id` (the shape is what
/// the assertions compare).
fn without_id(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut m = m.clone();
            m.remove("id");
            Value::Object(m)
        }
        other => other.clone(),
    }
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

extern "C" fn h_register_command(_ud: *mut c_void, payload: *const u8) {
    HOST.commands
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(serde_json::from_str(&read(payload)).unwrap_or(Value::Null));
}

extern "C" fn h_register_shortcut(_ud: *mut c_void, payload: *const u8) {
    HOST.shortcuts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(serde_json::from_str(&read(payload)).unwrap_or(Value::Null));
}

extern "C" fn h_register_flag(_ud: *mut c_void, payload: *const u8) {
    HOST.flags
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(serde_json::from_str(&read(payload)).unwrap_or(Value::Null));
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

/// A `ui_request` (scripted the way the real core drives it —
/// `CoreExtHost` blocks on the TUI's `extension_ui_response`, then the
/// extension sees only the answer): dialogs are answered with the
/// scripted extras; no scripted answer or a fire-and-forget method →
/// NULL.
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
        let mut answers = HOST.ui_answers.lock().unwrap_or_else(|e| e.into_inner());
        let a = answers.first().cloned();
        if a.is_some() {
            answers.remove(0);
        }
        a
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

// No-op slot: `plan-mode` registers no tools; a call is a host bug.
extern "C" fn h_register_tool(_ud: *mut c_void, _payload: *const u8) {}
extern "C" fn h_register_provider(_ud: *mut c_void, _payload: *const u8) {}
extern "C" fn h_register_mcp_server(
    _ud: *mut c_void,
    _name: *const u8,
    _config: *const u8,
) -> *const u8 {
    std::ptr::null() // hosted
}

/// The scripted `get_flag` (per-cycle map; `None` = no CLI
/// occurrence → the extension falls back to the registered default).
extern "C" fn h_get_flag(_ud: *mut c_void, name: *const u8) -> *const u8 {
    let flags = HOST.flag_values.lock().unwrap_or_else(|e| e.into_inner());
    match flags.get(&read(name)) {
        Some(v) if !v.is_null() => {
            let s = v.to_string();
            FLAG_BUF.with(|b| {
                let mut b = b.borrow_mut();
                b.clear();
                b.extend_from_slice(s.as_bytes());
                b.push(0);
                b.as_ptr()
            })
        }
        _ => std::ptr::null(),
    }
}

thread_local! {
    static FLAG_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

extern "C" fn h_send_user_message(_ud: *mut c_void, payload: *const u8) {
    HOST.sent_messages
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(serde_json::from_str(&read(payload)).unwrap_or(Value::Null));
}

extern "C" fn h_append_entry(_ud: *mut c_void, custom_type: *const u8, data: *const u8) {
    HOST.appended_entries
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((
            read(custom_type),
            serde_json::from_str(&read(data)).unwrap_or(Value::Null),
        ));
}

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
extern "C" fn h_set_active_tools(_ud: *mut c_void, payload: *const u8) {
    HOST.active_tools_sets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(serde_json::from_str(&read(payload)).unwrap_or(Value::Null));
}
extern "C" fn h_get_active_tools(_ud: *mut c_void) -> *const u8 {
    let names = HOST
        .live_tools
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let s = serde_json::to_string(&names).unwrap_or_else(|_| "[]".into());
    LIVE_BUF.with(|b| {
        let mut b = b.borrow_mut();
        b.clear();
        b.extend_from_slice(s.as_bytes());
        b.push(0);
        b.as_ptr()
    })
}
thread_local! {
    static LIVE_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}
extern "C" fn h_pane_update(_ud: *mut c_void, _pane_id: *const u8, _desc: *const u8) {}
extern "C" fn h_pane_close(_ud: *mut c_void, _pane_id: *const u8) {}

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

/// The plan-mode cdylib, next to the test binary (or one directory up
/// — the `deps/` layout).
fn dylib_path() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    // Cargo names the cdylib after the crate with DASHES AS UNDERSCORES
    // (`libplan_mode.<ext>` — the crate is `plan-mode`).
    let name = if cfg!(target_os = "macos") {
        "libplan_mode.dylib"
    } else if cfg!(windows) {
        "plan_mode.dll"
    } else {
        "libplan_mode.so"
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
        .args(["build", "-p", "plan-mode"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("cargo build of the plan-mode cdylib");
    assert!(
        status.success(),
        "cargo build of the plan-mode cdylib failed"
    );
    for c in &candidates {
        if c.exists() {
            return c.clone();
        }
    }
    panic!("plan-mode cdylib not found after build: {candidates:?}");
}

/// One init → drive → shutdown cycle (the cdylib is process-global:
/// the state is released by `shutdown`, a fresh `user_data` re-inits).
fn drive_cycle(lib: &Library, seed: &str, scenarios: impl FnOnce()) {
    let entry: Symbol<InitFn> =
        unsafe { lib.get(b"pi_ext_core_init_v2\0") }.expect("the ABI entry symbol");
    let init = *entry;
    let (api, seed_c) = vtable(seed);
    assert_eq!(unsafe { init(&api) }, 0, "init must succeed");
    // The host's LIVE active set starts as the seed's `activeTools` (the
    // core sends its live set; at load time the two coincide — a test
    // mutates it afterwards to simulate tools added after load).
    let seed_v: Value = serde_json::from_str(seed).unwrap_or(Value::Null);
    *HOST.live_tools.lock().unwrap_or_else(|e| e.into_inner()) = seed_v
        .get("activeTools")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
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

/// One event line over `on_event`; the parsed decision `data` (or
/// `null` for fire-and-forget / a null decision).
fn fire_event(cbs: &PiCoreExtCallbacks, ud: *mut c_void, name: &str, line: Value) -> Value {
    let r = (cbs.on_event)(ud, cstr(name).as_ptr(), cstr(&line.to_string()).as_ptr());
    if r.is_null() {
        return Value::Null;
    }
    serde_json::from_str(&read(r)).unwrap_or_else(|e| panic!("decision is not JSON: {e}"))
}

fn clear_records() {
    HOST.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    HOST.commands
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    HOST.shortcuts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    HOST.flags.lock().unwrap_or_else(|e| e.into_inner()).clear();
    HOST.ui_requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    HOST.sent_messages
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    HOST.appended_entries
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    HOST.active_tools_sets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    // The live set starts EMPTY; each cycle seeds it (the core sends
    // the live set as the `activeTools` seed at load).
    HOST.live_tools
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    *HOST.flag_values.lock().unwrap_or_else(|e| e.into_inner()) = std::collections::BTreeMap::new();
    *HOST.ui_answers.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
}

const TUI_SEED: &str =
    r#"{"mode":"tui","hasUi":true,"cwd":"/tmp/pm","activeTools":["read","bash","edit","write"]}"#;

#[test]
fn dlopen_host_drives_the_plan_mode_extension() {
    let path = dylib_path();
    let lib = unsafe { Library::new(&path) }.unwrap_or_else(|e| panic!("dlopen {path:?}: {e}"));

    // =================================================================
    // Cycle 1 — TUI + `--plan` (fresh session): the full plan →
    // select "Execute" → `[DONE:n]` tracking → `plan-complete` flow.
    // =================================================================
    clear_records();
    drive_cycle(&lib, TUI_SEED, || {
        let cbs = HOST
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect("install_callbacks");
        let ud = HOST.user_data.load(Ordering::Acquire);
        HOST.flag_values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert("plan".to_string(), json!(true));

        // The registration surface (upstream: flag `plan`, commands
        // `plan`/`todos`, shortcut Ctrl+Alt+P).
        assert_eq!(
            HOST.events.lock().unwrap().clone(),
            vec![
                "tool_call",
                "context_with_system",
                "before_agent_start",
                "turn_end",
                "agent_end",
                "session_start",
            ]
        );
        let commands = HOST.commands.lock().unwrap().clone();
        assert_eq!(
            commands.iter().map(|c| &c["name"]).collect::<Vec<_>>(),
            vec![&json!("plan"), &json!("todos")]
        );
        assert_eq!(
            commands[0]["description"],
            "Toggle plan mode (read-only exploration)"
        );
        let flags = HOST.flags.lock().unwrap().clone();
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0]["name"], "plan");
        assert_eq!(flags[0]["type"], "boolean");
        assert_eq!(flags[0]["default"], false);
        let shortcuts = HOST.shortcuts.lock().unwrap().clone();
        assert_eq!(shortcuts.len(), 1);
        assert_eq!(shortcuts[0]["key"], "ctrl+alt+p");

        // ---- session_start (fresh: no entries) — the `--plan` flag
        // enables plan mode: the snapshot + the plan-mode tool set +
        // the status footer (the restore never persists — upstream
        // parity).
        let r = fire_event(
            &cbs,
            ud,
            "session_start",
            json!({ "event": { "type": "session_start", "reason": "startup", "entries": [] } }),
        );
        assert_eq!(r, Value::Null, "session_start is fire-and-forget");
        assert_eq!(
            HOST.active_tools_sets.lock().unwrap().clone(),
            vec![json!([
                "read",
                "bash",
                "grep",
                "find",
                "ls",
                "questionnaire"
            ])]
        );
        assert!(
            HOST.appended_entries.lock().unwrap().is_empty(),
            "session_start does not persist"
        );
        let ui = HOST.ui_requests.lock().unwrap().clone();
        assert_eq!(
            ui.len(),
            2,
            "the status + the widget (no notify on session_start)"
        );
        let ui_shapes: Vec<Value> = HOST
            .ui_requests
            .lock()
            .unwrap()
            .iter()
            .map(without_id)
            .collect();
        assert_eq!(
            ui_shapes,
            vec![
                json!({ "method": "setStatus", "statusKey": "plan-mode", "statusText": "⏸ plan" }),
                json!({ "method": "setWidget", "widgetKey": "plan-todos", "widgetLines": null }),
            ]
        );

        // ---- tool_call: the bash allowlist (plan mode ON).
        let data = fire_event(
            &cbs,
            ud,
            "tool_call",
            json!({ "event": {
                "type": "tool_call", "toolCallId": "tc_1",
                "toolName": "bash", "input": { "command": "ls -la" } } }),
        );
        assert_eq!(data["result"], json!(null), "safe commands pass");
        let data = fire_event(
            &cbs,
            ud,
            "tool_call",
            json!({ "event": {
                "type": "tool_call", "toolCallId": "tc_2",
                "toolName": "bash", "input": { "command": "rm x" } } }),
        );
        assert_eq!(
            data,
            json!({
                "result": {
                    "block": true,
                    "reason": "Plan mode: command blocked (not allowlisted). Use /plan to disable plan mode first.\nCommand: rm x"
                },
                "input": { "command": "rm x" }
            })
        );
        // A non-bash tool never blocks.
        let data = fire_event(
            &cbs,
            ud,
            "tool_call",
            json!({ "event": {
                "type": "tool_call", "toolCallId": "tc_3",
                "toolName": "edit", "input": { "path": "x" } } }),
        );
        assert_eq!(data["result"], json!(null));

        // ---- before_agent_start: the user run gets the plan-mode
        // context; the custom-triggered run (the execute path) skips
        // it.
        let data = fire_event(
            &cbs,
            ud,
            "before_agent_start",
            json!({ "event": {
                "type": "before_agent_start", "messageType": "user",
                "prompt": "plan the refactor" } }),
        );
        let msgs = data["messages"].as_array().cloned().unwrap_or_default();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["customType"], "plan-mode-context");
        assert_eq!(msgs[0]["display"], false);
        assert!(msgs[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("[PLAN MODE ACTIVE]"));
        let data = fire_event(
            &cbs,
            ud,
            "before_agent_start",
            json!({ "event": {
                "type": "before_agent_start", "messageType": "custom",
                "message": { "role": "custom", "customType": "plan-mode-execute",
                    "content": [{ "type": "text", "text": "Execute the plan." }] } } }),
        );
        assert!(
            data.get("messages").is_none() || data["messages"].is_null(),
            "the custom-triggered run skips the injection: {data}"
        );

        // ---- context_with_system: plan mode ON → no filter.
        let convo = json!([
            { "role": "system", "content": "sys" },
            { "role": "custom", "customType": "plan-mode-context", "content": "[PLAN MODE ACTIVE]" },
            { "role": "user", "content": "hi" },
        ]);
        let data = fire_event(
            &cbs,
            ud,
            "context_with_system",
            json!({ "event": { "type": "context_with_system", "messages": convo } }),
        );
        assert_eq!(
            data.as_array().unwrap().len(),
            3,
            "plan mode ON: unfiltered"
        );

        // ---- agent_end (plan mode, hasUi): extract the plan, the
        // select dialog — scripted "Execute the plan (track progress)".
        HOST.ui_answers
            .lock()
            .unwrap()
            .push(json!({ "value": "Execute the plan (track progress)" }));
        let assistant = json!({ "role": "assistant", "content": [
            { "type": "text", "text": "Here is the plan.\n\nPlan:\n1. First step here\n2. Second step here" }
        ]});
        fire_event(
            &cbs,
            ud,
            "agent_end",
            json!({ "event": { "type": "agent_end", "messages": [
                { "role": "user", "content": "plan the refactor" },
                assistant,
            ] } }),
        );
        // The select prompt (the original's title + options, byte for byte).
        let ui = HOST.ui_requests.lock().unwrap().clone();
        let select = ui
            .iter()
            .find(|r| r["method"] == "select")
            .expect("the select dialog");
        assert_eq!(select["title"], "Plan mode - what next?");
        assert_eq!(
            select["options"],
            json!([
                "Execute the plan (track progress)",
                "Stay in plan mode",
                "Refine the plan"
            ])
        );
        // The execute branch: the restored tools (the snapshot), the
        // persisted executing state, the todo-list card (followUp),
        // the execute marker (triggerTurn + followUp).
        let sets = HOST.active_tools_sets.lock().unwrap().clone();
        assert_eq!(
            sets.last(),
            Some(&json!(["read", "bash", "edit", "write"])),
            "restoreNormalModeTools returns the snapshot"
        );
        let entries = HOST.appended_entries.lock().unwrap().clone();
        let executing_entry = entries
            .iter()
            .find(|(_, d)| d.get("executing").and_then(Value::as_bool) == Some(true))
            .expect("the persisted executing state");
        assert_eq!(executing_entry.1["enabled"], false);
        assert_eq!(executing_entry.1["todos"].as_array().unwrap().len(), 2);
        let sent = HOST.sent_messages.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["customType"], "plan-todo-list");
        assert_eq!(sent[0]["deliverAs"], "followUp");
        assert_eq!(sent[0]["display"], true);
        assert!(sent[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("**Plan Steps (2):**"));
        assert_eq!(sent[1]["customType"], "plan-mode-execute");
        assert_eq!(sent[1]["triggerTurn"], true);
        assert_eq!(sent[1]["deliverAs"], "followUp");
        assert!(sent[1]["text"]
            .as_str()
            .unwrap()
            .starts_with("Execute the plan."));
        assert!(sent[1]["text"]
            .as_str()
            .unwrap()
            .contains("Start with: First step here"));
        // The progress footer + the todo widget lines.
        let ui_shapes: Vec<Value> = HOST
            .ui_requests
            .lock()
            .unwrap()
            .iter()
            .map(without_id)
            .collect();
        assert!(ui_shapes.contains(&json!({
            "method": "setStatus", "statusKey": "plan-mode", "statusText": "📋 0/2"
        })));
        assert!(ui_shapes.contains(&json!({
            "method": "setWidget", "widgetKey": "plan-todos",
            "widgetLines": ["☐ First step here", "☐ Second step here"]
        })));

        // ---- turn_end: the [DONE:n] tracking (step 1).
        fire_event(
            &cbs,
            ud,
            "turn_end",
            json!({ "event": { "type": "turn_end", "turnIndex": 0, "message": assistant_msg("First step done [DONE:1]") } }),
        );
        let entries = HOST.appended_entries.lock().unwrap().clone();
        let last = entries.last().unwrap();
        assert_eq!(last.1["todos"][0]["completed"], true);
        assert_eq!(last.1["todos"][1]["completed"], false);
        let ui_shapes: Vec<Value> = HOST
            .ui_requests
            .lock()
            .unwrap()
            .iter()
            .map(without_id)
            .collect();
        assert!(ui_shapes.contains(&json!({
            "method": "setStatus", "statusKey": "plan-mode", "statusText": "📋 1/2"
        })));

        // ---- turn_end: step 2 (the prose phrasing).
        fire_event(
            &cbs,
            ud,
            "turn_end",
            json!({ "event": { "type": "turn_end", "turnIndex": 1, "message": assistant_msg("Step 2 finished") } }),
        );

        // ---- agent_end: everything complete → the `plan-complete`
        // card (nextTurn — no extra run) + the cleared state.
        fire_event(
            &cbs,
            ud,
            "agent_end",
            json!({ "event": { "type": "agent_end", "messages": [
                assistant_msg("Step 2 finished"),
            ] } }),
        );
        let sent = HOST.sent_messages.lock().unwrap().clone();
        assert_eq!(sent.len(), 3, "the plan-complete card");
        assert_eq!(sent[2]["customType"], "plan-complete");
        assert_eq!(sent[2]["deliverAs"], "nextTurn");
        assert_eq!(sent[2].get("triggerTurn"), None);
        assert_eq!(sent[2]["display"], true);
        assert_eq!(
            sent[2]["text"],
            "**Plan Complete!** ✓\n\n~~First step here~~\n~~Second step here~~"
        );
        let entries = HOST.appended_entries.lock().unwrap().clone();
        let last = entries.last().unwrap();
        assert_eq!(last.1["executing"], false);
        assert_eq!(last.1["todos"], json!([]));
    });

    // =================================================================
    // Cycle 2 — TUI (resume): the `plan-mode` entry restore + the
    // post-`plan-mode-execute` completion re-scan (the stale
    // `[DONE:1]` BEFORE the marker must not count).
    // =================================================================
    clear_records();
    drive_cycle(&lib, TUI_SEED, || {
        let cbs = HOST
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect("install_callbacks");
        let ud = HOST.user_data.load(Ordering::Acquire);
        // No `--plan` flag this cycle.
        let entries = json!([
            { "type": "custom", "customType": "plan-mode", "data": {
                "enabled": false,
                "todos": [
                    { "step": 1, "text": "First step here", "completed": true },
                    { "step": 2, "text": "Second step here", "completed": false },
                ],
                "executing": true } },
            { "type": "message", "message": assistant_msg("[DONE:1]") },
            { "type": "custom_message", "customType": "plan-mode-execute",
              "content": [{ "type": "text", "text": "Execute the plan." }] },
            { "type": "message", "message": assistant_msg("Step 2 finished") },
        ]);
        fire_event(
            &cbs,
            ud,
            "session_start",
            json!({ "event": { "type": "session_start", "reason": "resume", "entries": entries } }),
        );
        // Plan mode is OFF (enabled false): no tool set change, no
        // persistence (the restore never persists).
        assert!(HOST.active_tools_sets.lock().unwrap().is_empty());
        assert!(HOST.appended_entries.lock().unwrap().is_empty());
        // The re-scan (AFTER the execute marker): step 1 already
        // complete, step 2 via the prose "Step 2 finished". The status
        // shows the restored executing progress.
        let ui_shapes: Vec<Value> = HOST
            .ui_requests
            .lock()
            .unwrap()
            .iter()
            .map(without_id)
            .collect();
        assert!(ui_shapes.contains(&json!({
            "method": "setStatus", "statusKey": "plan-mode", "statusText": "📋 2/2"
        })));
        assert!(ui_shapes.contains(&json!({
            "method": "setWidget", "widgetKey": "plan-todos",
            "widgetLines": ["☑ First step here", "☑ Second step here"]
        })));
        // agent_end: the executing branch sees all complete → the
        // `plan-complete` card + the cleared state.
        fire_event(
            &cbs,
            ud,
            "agent_end",
            json!({ "event": { "type": "agent_end", "messages": [
                assistant_msg("All steps complete"),
            ] } }),
        );
        let sent = HOST.sent_messages.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["customType"], "plan-complete");
        assert_eq!(sent[0]["deliverAs"], "nextTurn");
        let entries = HOST.appended_entries.lock().unwrap().clone();
        assert_eq!(entries.last().unwrap().1["executing"], false);
        assert_eq!(entries.last().unwrap().1["todos"], json!([]));
    });

    // =================================================================
    // Cycle 3 — TUI (resumed plan mode): a new plan + the "Refine the
    // plan" editor path (the card + the refined user message, both
    // followUp — no run).
    // =================================================================
    clear_records();
    drive_cycle(&lib, TUI_SEED, || {
        let cbs = HOST
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect("install_callbacks");
        let ud = HOST.user_data.load(Ordering::Acquire);
        let entries = json!([
            { "type": "custom", "customType": "plan-mode", "data": {
                "enabled": true, "todos": [], "executing": false,
                "toolsBeforePlanMode": ["read", "bash", "edit", "write"] } },
        ]);
        fire_event(
            &cbs,
            ud,
            "session_start",
            json!({ "event": { "type": "session_start", "reason": "resume", "entries": entries } }),
        );
        // The restored plan mode: the plan tools from the RESTORED
        // snapshot (not a re-snapshot).
        assert_eq!(
            HOST.active_tools_sets.lock().unwrap().clone(),
            vec![json!([
                "read",
                "bash",
                "grep",
                "find",
                "ls",
                "questionnaire"
            ])]
        );
        // The plan (a new assistant message) → select → "Refine the
        // plan" → the editor → "make it faster" (two queued dialog
        // answers, consumed in order).
        HOST.ui_answers
            .lock()
            .unwrap()
            .push(json!({ "value": "Refine the plan" }));
        HOST.ui_answers
            .lock()
            .unwrap()
            .push(json!({ "value": "make it faster" }));
        fire_event(
            &cbs,
            ud,
            "agent_end",
            json!({ "event": { "type": "agent_end", "messages": [
                assistant_msg("Plan:\n1. Alpha step one\n2. Beta step two"),
            ] } }),
        );
        let ui = HOST.ui_requests.lock().unwrap().clone();
        let dialogs: Vec<&Value> = ui
            .iter()
            .filter(|r| r["method"] == "select" || r["method"] == "editor")
            .collect();
        assert_eq!(dialogs.len(), 2, "select + editor");
        assert_eq!(dialogs[0]["method"], "select");
        assert_eq!(dialogs[1]["method"], "editor");
        assert_eq!(dialogs[1]["title"], "Refine the plan:");
        let sent = HOST.sent_messages.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        // The refine path: the todo card (followUp) + the refined user
        // message (followUp) — no run, plan mode stays ON.
        assert_eq!(sent[0]["customType"], "plan-todo-list");
        assert_eq!(sent[0]["deliverAs"], "followUp");
        assert_eq!(sent[1]["text"], "make it faster");
        assert_eq!(sent[1]["deliverAs"], "followUp");
        assert_eq!(sent[1].get("customType"), None);
        // Plan mode is still ON, not executing (the refine path keeps
        // it).
        let entries = HOST.appended_entries.lock().unwrap().clone();
        assert_eq!(entries.last().unwrap().1["enabled"], true);
        assert_eq!(entries.last().unwrap().1["executing"], false);
    });

    // =================================================================
    // Cycle 4 — TUI + `--plan` (v2 LIVE `get_active_tools`): the stale-
    // snapshot bug fix. A late MCP `direct` tool joins the host's live
    // set AFTER load; the plan-mode snapshot must capture it (the v1
    // load-time seed could not), and the restore must return it.
    // =================================================================
    clear_records();
    drive_cycle(&lib, TUI_SEED, || {
        let cbs = HOST
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect("install_callbacks");
        let ud = HOST.user_data.load(Ordering::Acquire);
        // After load: a late MCP `direct` tool joins the live set.
        HOST.live_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push("mcp_late_tool".to_string());
        HOST.flag_values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert("plan".to_string(), json!(true));

        // session_start (--plan): plan mode ON — the snapshot reads the
        // LIVE set (seed + the late tool), the plan set is recorded.
        fire_event(
            &cbs,
            ud,
            "session_start",
            json!({ "event": { "type": "session_start", "reason": "startup", "entries": [] } }),
        );
        let sets = HOST.active_tools_sets.lock().unwrap().clone();
        assert_eq!(sets.len(), 1, "the plan-mode set: {sets:?}");
        // The plan set keeps the late tool (an active tool that plan
        // mode doesn't manage) + the plan tools — the plan set is built
        // FROM the snapshot, so this is the snapshot saw-it proof.
        assert_eq!(
            sets[0],
            json!([
                "read",
                "bash",
                "mcp_late_tool",
                "grep",
                "find",
                "ls",
                "questionnaire"
            ]),
            "the live snapshot feeds the plan set"
        );
        // Toggle OFF (`plan` command): the restore returns the TRUE
        // pre-plan set — including the late tool. (session_start never
        // persists — upstream parity; the toggle does, with the CLEARED
        // state after the restore.)
        let r = (cbs.invoke_command)(ud, cstr("plan").as_ptr(), cstr("{}").as_ptr());
        assert!(r.is_null() || !read(r).is_empty(), "the command ran");
        let sets = HOST.active_tools_sets.lock().unwrap().clone();
        assert_eq!(sets.len(), 2, "enable + restore: {sets:?}");
        assert_eq!(
            sets[1],
            json!(["read", "bash", "edit", "write", "mcp_late_tool"]),
            "the restored set includes the late tool (the v1 seed would have dropped it)"
        );
        let entries = HOST.appended_entries.lock().unwrap().clone();
        assert_eq!(entries.len(), 1, "the toggle persists once: {entries:?}");
        assert_eq!(entries.last().unwrap().1["enabled"], false);
        assert!(
            entries
                .last()
                .unwrap()
                .1
                .get("toolsBeforePlanMode")
                .is_none(),
            "the restored snapshot is cleared from the state"
        );
    });
}

/// An assistant wire message (text only).
fn assistant_msg(text: &str) -> Value {
    json!({ "role": "assistant", "content": [{ "type": "text", "text": text }] })
}
