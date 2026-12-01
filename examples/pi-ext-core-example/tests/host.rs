//! The dlopen test host (WP-1206, ADR 0006): loads the example
//! cdylib (`pi_ext_core_example`), builds the [`PiCoreApi`] vtable,
//! runs init, and drives the extension through the callback table it
//! installed. Evidence:
//! - the entry symbol loads, init returns 0, the `ready` snapshot
//!   lands in the host registry (tools / commands / flags / shortcuts
//!   / providers / events / MCP),
//! - the JSON round-trips: `invoke_tool` (echo + the host-side
//!   `execute_tool`), `invoke_command` (init report incl. the
//!   `get_flag` round-trip, the `ui_request` dialogs),
//! - the `ui.custom` pane (v6): the component's first host call is
//!   `next_key` (before any `update`) — the shared lazy-open opens
//!   the pane on it (the host sees the first `pane_update`), the host
//!   pumps the key from a thread other than the one blocked in the
//!   trampoline, the pane ends with `done` → `pane_close`; a hung
//!   component resolves to the default at the seed's `paneTimeoutMs`
//!   and the opened pane is closed (the core target's capability
//!   timeout),
//! - the `tool_call` decision event (block) and its F&F twin,
//! - the provider stream (`provider_stream_open`/`_next`/`_close`),
//! - the ADR 0006 fault boundary: a panicking command is caught by
//!   the trampoline's in-cdylib `catch_unwind` (a cross-DSO panic is a
//!   foreign exception the host's runtime cannot catch), the extension
//!   is marked faulted (refusing further calls), the host marks it
//!   via the `FAULT_MARKER` and skips it, and the host continues,
//! - `shutdown` + re-init work; an ABI version mismatch is a clean
//!   init failure (non-zero), never a crash.

use libloading::{Library, Symbol};
use pi_ext::core::{PiCoreApi, PiCoreExtCallbacks, FAULT_MARKER, PI_EXT_CORE_API_VERSION};
use serde_json::{json, Value};
use std::ffi::{c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::Mutex;

type InitFn = unsafe extern "C" fn(*const PiCoreApi) -> i32;

// =====================================================================
// host state (what the vtable functions record)
// =====================================================================

static HOST: Host = Host {
    tools: Mutex::new(Vec::new()),
    commands: Mutex::new(Vec::new()),
    flags: Mutex::new(Vec::new()),
    shortcuts: Mutex::new(Vec::new()),
    providers: Mutex::new(Vec::new()),
    events: Mutex::new(Vec::new()),
    mcp: Mutex::new(Vec::new()),
    ui_fires: Mutex::new(Vec::new()),
    messages: Mutex::new(Vec::new()),
    entries: Mutex::new(Vec::new()),
    session_names: Mutex::new(Vec::new()),
    thinking: Mutex::new(Vec::new()),
    models: Mutex::new(Vec::new()),
    active_tools: Mutex::new(Vec::new()),
    panes_opened: Mutex::new(Vec::new()),
    panes_closed: Mutex::new(Vec::new()),
    callbacks: Mutex::new(None),
    user_data: AtomicPtr::new(std::ptr::null_mut()),
    faulted: AtomicBool::new(false),
};

struct Host {
    tools: Mutex<Vec<String>>,
    commands: Mutex<Vec<String>>,
    flags: Mutex<Vec<String>>,
    shortcuts: Mutex<Vec<String>>,
    providers: Mutex<Vec<String>>,
    events: Mutex<Vec<String>>,
    mcp: Mutex<Vec<String>>,
    /// The fire-and-forget `ui_request` methods (recorded in order).
    ui_fires: Mutex<Vec<String>>,
    /// The `send_user_message` texts.
    messages: Mutex<Vec<String>>,
    /// The `append_entry` (customType, data) pairs.
    entries: Mutex<Vec<(String, Value)>>,
    session_names: Mutex<Vec<String>>,
    thinking: Mutex<Vec<String>>,
    models: Mutex<Vec<Value>>,
    active_tools: Mutex<Vec<Value>>,
    /// The lazily opened pane ids (the host opens on the first
    /// `pane_update`).
    panes_opened: Mutex<Vec<String>>,
    panes_closed: Mutex<Vec<String>>,
    callbacks: Mutex<Option<PiCoreExtCallbacks>>,
    /// The extension state pointer the callbacks were installed with.
    user_data: AtomicPtr<c_void>,
    /// The ADR 0006 fault flag.
    faulted: AtomicBool,
}

fn push(v: &Mutex<Vec<String>>, s: String) {
    v.lock().unwrap_or_else(|e| e.into_inner()).push(s);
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

// The host's JSON return (the extension copies it before the next
// call on this thread).
thread_local! {
    static HOST_OUT: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn host_out(s: &str) -> *const u8 {
    HOST_OUT.with(|b| {
        let mut b = b.borrow_mut();
        b.clear();
        b.extend_from_slice(s.as_bytes());
        b.push(0);
        b.as_ptr()
    })
}

/// A NUL-terminated C string whose `as_ptr()` yields the vtable's
/// `*const u8` byte-pointer type (portable across `c_char` variants —
/// `i8` on x86_64, `u8` on aarch64; the same pattern as pi-ext's
/// `CStr8`).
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

extern "C" fn h_register_tool(_ud: *mut c_void, payload: *const u8) {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    push(
        &HOST.tools,
        v.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    );
}

extern "C" fn h_on(_ud: *mut c_void, name: *const u8) {
    push(&HOST.events, read(name));
}

extern "C" fn h_register_command(_ud: *mut c_void, payload: *const u8) {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    push(
        &HOST.commands,
        v.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    );
}

extern "C" fn h_register_shortcut(_ud: *mut c_void, payload: *const u8) {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    push(
        &HOST.shortcuts,
        v.get("key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    );
}

extern "C" fn h_register_flag(_ud: *mut c_void, payload: *const u8) {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    push(
        &HOST.flags,
        v.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    );
}

extern "C" fn h_register_provider(_ud: *mut c_void, payload: *const u8) {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    push(
        &HOST.providers,
        v.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    );
}

extern "C" fn h_register_mcp_server(
    _ud: *mut c_void,
    name: *const u8,
    _config: *const u8,
) -> *const u8 {
    push(&HOST.mcp, read(name));
    std::ptr::null() // hosted
}

extern "C" fn h_install_callbacks(ud: *mut c_void, cbs: *const PiCoreExtCallbacks) {
    // SAFETY: the extension keeps the table valid (a static in the
    // cdylib).
    *HOST.callbacks.lock().unwrap_or_else(|e| e.into_inner()) = Some(unsafe { *cbs });
    HOST.user_data.store(ud, Ordering::Release);
}

extern "C" fn h_get_flag(_ud: *mut c_void, name: *const u8) -> *const u8 {
    match read(name).as_str() {
        "who" => host_out(&json!("host").to_string()),
        _ => std::ptr::null(), // no CLI occurrence
    }
}

extern "C" fn h_ui_request(_ud: *mut c_void, payload: *const u8) -> *const u8 {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    match v.get("method").and_then(Value::as_str).unwrap_or_default() {
        "select" => host_out(&json!({ "cancelled": false, "value": "a" }).to_string()),
        "confirm" => host_out(&json!({ "cancelled": false, "confirmed": true }).to_string()),
        "input" => host_out(&json!({ "cancelled": false, "value": "typed" }).to_string()),
        "editor" => host_out(&json!({ "cancelled": false, "value": "edited" }).to_string()),
        // Fire-and-forget: record, no answer.
        m => {
            push(&HOST.ui_fires, m.to_string());
            std::ptr::null()
        }
    }
}

extern "C" fn h_send_user_message(_ud: *mut c_void, payload: *const u8) {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    push(
        &HOST.messages,
        v.get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    );
}

extern "C" fn h_append_entry(_ud: *mut c_void, custom_type: *const u8, data: *const u8) {
    let d: Value = serde_json::from_str(&read(data)).unwrap_or(Value::Null);
    HOST.entries
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((read(custom_type), d));
}

extern "C" fn h_set_session_name(_ud: *mut c_void, name: *const u8) {
    push(&HOST.session_names, read(name));
}

extern "C" fn h_set_model(_ud: *mut c_void, payload: *const u8) -> i32 {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    HOST.models
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(v);
    1
}

extern "C" fn h_set_thinking_level(_ud: *mut c_void, level: *const u8) {
    push(&HOST.thinking, read(level));
}

extern "C" fn h_execute_tool(_ud: *mut c_void, payload: *const u8) -> *const u8 {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    match v
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "hosttool" => {
            host_out(&json!({ "content": [{ "type": "text", "text": "from host" }] }).to_string())
        }
        n => host_out(&json!({ "error": format!("host has no tool {n}") }).to_string()),
    }
}

extern "C" fn h_exec(_ud: *mut c_void, _payload: *const u8) -> *const u8 {
    host_out(&json!({ "stdout": "host-out\n", "stderr": "", "code": 7, "killed": false, "truncated": false }).to_string())
}

extern "C" fn h_set_active_tools(_ud: *mut c_void, payload: *const u8) {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    HOST.active_tools
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(v);
}

extern "C" fn h_pane_update(_ud: *mut c_void, pane_id: *const u8, _desc: *const u8) {
    let id = read(pane_id);
    let mut opened = HOST.panes_opened.lock().unwrap_or_else(|e| e.into_inner());
    if !opened.contains(&id) {
        opened.push(id); // the pane opens lazily on the first update
    }
}

extern "C" fn h_pane_close(_ud: *mut c_void, pane_id: *const u8) {
    push(&HOST.panes_closed, read(pane_id));
}

extern "C" fn h_get_active_tools(_ud: *mut c_void) -> *const u8 {
    std::ptr::null() // no live-set mechanism (the port keeps its mirror)
}

fn vtable(version: u32, seed: &str) -> (PiCoreApi, Cstr8) {
    let seed_c = cstr(seed);
    (
        PiCoreApi {
            abi_version: version,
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

/// The ADR 0006 host-side fault boundary (the backstop half): the
/// host wraps every core→extension call in `catch_unwind` and treats
/// the extension's [`FAULT_MARKER`] error — the trampoline's in-cdylib
/// catch (the reliable half: a cross-DSO panic is a foreign exception
/// this runtime cannot catch) — as a fault: marked, skipped for the
/// rest of the session, host continues.
fn guarded<F: FnOnce() -> *const u8 + std::panic::UnwindSafe>(f: F) -> Option<*const u8> {
    if HOST.faulted.load(Ordering::SeqCst) {
        return None; // faulted: skipped
    }
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => {
            if !r.is_null() && read(r).contains(FAULT_MARKER) {
                HOST.faulted.store(true, Ordering::SeqCst);
                eprintln!("[host] extension faulted ({FAULT_MARKER}) — skipped for the rest of the session");
                None
            } else {
                Some(r)
            }
        }
        Err(_) => {
            HOST.faulted.store(true, Ordering::SeqCst);
            eprintln!(
                "[host] extension faulted (unwind backstop) — skipped for the rest of the session"
            );
            None
        }
    }
}

/// The example cdylib, next to the test binary (or one directory up —
/// the `deps/` layout); built via cargo when `cargo test` did not
/// build it.
fn dylib_path() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let name = if cfg!(target_os = "macos") {
        "libpi_ext_core_example.dylib"
    } else if cfg!(target_os = "windows") {
        "pi_ext_core_example.dll"
    } else {
        "libpi_ext_core_example.so"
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
        .args(["build", "-p", "pi-ext-core-example"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("cargo build of the example cdylib");
    assert!(status.success(), "cargo build of the example cdylib failed");
    for c in &candidates {
        if c.exists() {
            return c.clone();
        }
    }
    panic!("example cdylib not found after build: {candidates:?}");
}

#[test]
fn dlopen_host_drives_the_example_extension() {
    let path = dylib_path();
    let lib = unsafe { Library::new(&path) }.unwrap_or_else(|e| panic!("dlopen {path:?}: {e}"));
    // The entry symbol loads; an unknown symbol is a clean error.
    assert!(unsafe { lib.get::<Symbol<InitFn>>(b"definitely_not_here\0") }.is_err());
    let entry: Symbol<InitFn> =
        unsafe { lib.get(b"pi_ext_core_init_v2\0") }.expect("the ABI entry symbol");
    let init = *entry;

    let seed = json!({
        "mode": "json",
        "cwd": "/tmp/example",
        "model": { "provider": "faketest", "id": "echo-1" },
        // The core target's pane capability timeout (the stdio
        // target's negotiated `timeoutMs` counterpart — the core
        // target has no handshake): 400 ms keeps the hang scenario
        // fast.
        "paneTimeoutMs": 400,
    })
    .to_string();

    // An ABI version mismatch is a clean init failure (non-zero, no
    // crash) — even before a successful init.
    let (api_v2, seed_c) = vtable(PI_EXT_CORE_API_VERSION + 1, &seed);
    assert_ne!(
        unsafe { init(&api_v2) },
        0,
        "a version mismatch must fail init"
    );
    let _ = seed_c; // keep the string alive (it outlives the call)

    // The successful init.
    let (api, seed_c) = vtable(PI_EXT_CORE_API_VERSION, &seed);
    assert_eq!(unsafe { init(&api) }, 0, "init must succeed");
    let _ = seed_c;

    // The `ready` snapshot landed in the host registry.
    assert_eq!(*HOST.tools.lock().unwrap(), vec!["echo", "nested"]);
    assert_eq!(
        *HOST.commands.lock().unwrap(),
        vec!["info", "ui", "pane", "boom"]
    );
    assert_eq!(*HOST.flags.lock().unwrap(), vec!["who"]);
    assert_eq!(*HOST.shortcuts.lock().unwrap(), vec!["Ctrl+X"]);
    assert_eq!(*HOST.providers.lock().unwrap(), vec!["faketest"]);
    assert_eq!(*HOST.events.lock().unwrap(), vec!["tool_call"]);
    assert_eq!(*HOST.mcp.lock().unwrap(), vec!["docs"]);
    let cbs = HOST
        .callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .expect("install_callbacks");
    let ud = HOST.user_data.load(Ordering::Acquire);
    assert!(!ud.is_null());

    // The init-time vtable round-trips (the host recorded them).
    assert_eq!(*HOST.messages.lock().unwrap(), vec!["example: hello"]);
    assert_eq!(
        *HOST.entries.lock().unwrap(),
        vec![("example".to_string(), json!({ "hello": true }))]
    );
    assert_eq!(*HOST.session_names.lock().unwrap(), vec!["example-session"]);
    assert_eq!(*HOST.thinking.lock().unwrap(), vec!["low"]);

    // invoke_tool: the JSON round-trip.
    let r = guarded(|| {
        (cbs.invoke_tool)(
            ud,
            cstr("echo").as_ptr(),
            cstr(&json!({ "msg": "hi" }).to_string()).as_ptr(),
        )
    })
    .expect("invoke_tool echo");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(v["content"][0]["text"], "hi");

    // invoke_tool: a missing `msg` is an `isError` tool result (the
    // echo handler validates — the reference shape for the core-ext
    // ports).
    let r = guarded(|| (cbs.invoke_tool)(ud, cstr("echo").as_ptr(), cstr("{}").as_ptr()))
        .expect("invoke_tool echo invalid input");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(
        v,
        json!({
            "content": [{ "type": "text", "text": "echo: missing or non-string 'msg'" }],
            "isError": true
        })
    );

    // invoke_tool → the host-side execute_tool (the host answers
    // `hosttool` with its own result).
    let r = guarded(|| (cbs.invoke_tool)(ud, cstr("nested").as_ptr(), cstr("{}").as_ptr()))
        .expect("invoke_tool nested");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    let text = v["content"][0]["text"].as_str().unwrap_or_default();
    let nested: Value = serde_json::from_str(text).unwrap();
    assert_eq!(nested["content"][0]["text"], "from host");

    // invoke_tool: an unknown tool is an error JSON, not a crash.
    let r = guarded(|| (cbs.invoke_tool)(ud, cstr("nope").as_ptr(), cstr("{}").as_ptr()))
        .expect("invoke_tool unknown");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert!(v.get("error").is_some());

    // invoke_command `info`: the init-time report (the `get_flag`
    // round-trip — the host answered "host" for `--who`).
    let r = guarded(|| (cbs.invoke_command)(ud, cstr("info").as_ptr(), cstr("").as_ptr()))
        .expect("invoke_command info");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(v["who"], json!("host"));
    assert_eq!(v["cwd"], "/tmp/example");
    assert_eq!(v["model"]["provider"], "faketest");

    // invoke_command `ui`: the `ui_request` dialog round-trips + the
    // fire-and-forget `notify`.
    let r = guarded(|| (cbs.invoke_command)(ud, cstr("ui").as_ptr(), cstr("").as_ptr()))
        .expect("invoke_command ui");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(v["select"], json!("a"));
    assert_eq!(v["confirm"], json!(true));
    assert_eq!(*HOST.ui_fires.lock().unwrap(), vec!["notify"]);

    // The `ui.custom` pane (v6): the component's first host call is
    // `next_key` (before any `update`) — the shared lazy-open (the
    // same `dispatch::PaneState` the stdio target uses) must open the
    // pane on it: the host sees the first `pane_update` (the open
    // signal — the core vtable has no `pane_open` slot; the host opens
    // lazily on the first update) and pumps the key from a thread
    // other than the one blocked in the trampoline (the ABI threading
    // contract). `done` ends the pane → `pane_close`.
    let (pane_id_tx, pane_id_rx) = std::sync::mpsc::channel::<String>();
    // Raw pointers are not `Send` — cross the thread as a `usize`.
    let ud_num = ud as usize;
    std::thread::spawn(move || {
        let ud = ud_num as *mut c_void;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let id = loop {
            {
                let opened = HOST.panes_opened.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(id) = opened.first().cloned() {
                    break id;
                }
            }
            if std::time::Instant::now() > deadline {
                panic!("the pane never opened on the host");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        (cbs.on_pane_key)(
            ud,
            cstr(&id).as_ptr(),
            cstr(&json!({ "code": "enter" }).to_string()).as_ptr(),
        );
        let _ = pane_id_tx.send(id);
    });
    let r = guarded(|| (cbs.invoke_command)(ud, cstr("pane").as_ptr(), cstr("").as_ptr()))
        .expect("invoke_command pane");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(v, json!("enter"), "the pane resolves with the pumped key");
    let pane_id = pane_id_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the host thread pumped the pane key");
    assert_eq!(
        *HOST.panes_opened.lock().unwrap_or_else(|e| e.into_inner()),
        vec![pane_id.clone()],
        "the pane opened on its first host call (next_key, before any real update)"
    );
    assert_eq!(
        *HOST.panes_closed.lock().unwrap_or_else(|e| e.into_inner()),
        vec![pane_id],
        "the pane closed on done"
    );

    // Bug-fix pin (1): a hung pane component must not wedge the host
    // thread forever — the core target enforces the pane's capability
    // timeout itself (the host thread blocked in the trampoline cannot
    // time the pane out; the stdio target's fixed behavior): the seed
    // `paneTimeoutMs` (400 ms) fires, the pane resolves to the
    // upstream default (`null`) and the opened pane is closed.
    let r = guarded(|| (cbs.invoke_command)(ud, cstr("pane").as_ptr(), cstr("hang").as_ptr()))
        .expect("invoke_command pane (hang)");
    assert_eq!(
        read(r),
        "null",
        "the timeout resolves to the upstream default"
    );
    let opened = HOST
        .panes_opened
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let closed = HOST
        .panes_closed
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(opened.len(), 2, "two panes opened (happy + hang)");
    assert_eq!(
        closed.last(),
        opened.last(),
        "the timed-out pane was closed"
    );

    // on_event: the `tool_call` decision (block) and its F&F twin.
    let payload = json!({
        "event": {
            "type": "tool_call",
            "toolCallId": "tc-1",
            "toolName": "t",
            "input": { "dangerous": true },
        },
    })
    .to_string();
    let r = guarded(|| (cbs.on_event)(ud, cstr("tool_call").as_ptr(), cstr(&payload).as_ptr()))
        .expect("on_event decision");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(v["result"]["block"], json!(true));
    assert_eq!(v["input"]["dangerous"], json!(true));
    let payload = json!({
        "event": {
            "type": "tool_call",
            "toolCallId": "tc-2",
            "toolName": "t",
            "input": {},
        },
    })
    .to_string();
    let r = guarded(|| (cbs.on_event)(ud, cstr("tool_call").as_ptr(), cstr(&payload).as_ptr()))
        .expect("on_event fff");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    // A non-decision: the handler's result is null (the decision line
    // still carries the final input).
    assert!(v["result"].is_null());

    // The provider stream: ack, events, the terminal `done`, then NULL.
    let open_payload = json!({
        "streamId": "s1",
        "model": { "provider": "faketest", "id": "echo-1" },
        "messages": [{ "role": "user", "content": "hi" }],
    })
    .to_string();
    let r = guarded(|| (cbs.provider_stream_open)(ud, cstr(&open_payload).as_ptr()))
        .expect("provider_stream_open");
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(v["streamId"], "s1");
    let types = (0..3)
        .map(|_| {
            let r = guarded(|| (cbs.provider_stream_next)(ud, cstr("s1").as_ptr()))
                .expect("provider_stream_next");
            assert!(!r.is_null(), "the stream has events");
            let v: Value = serde_json::from_str(&read(r)).unwrap();
            v.get("type").cloned().unwrap_or(Value::Null)
        })
        .collect::<Vec<_>>();
    assert_eq!(types[0], json!("start"));
    assert_eq!(types[1], json!("text_delta"));
    assert_eq!(types[2], json!("done"));
    // After the terminal event, the stream is over (NULL).
    let r = guarded(|| (cbs.provider_stream_next)(ud, cstr("s1").as_ptr()))
        .expect("provider_stream_next (end)");
    assert!(r.is_null(), "the stream must end");
    (cbs.provider_stream_close)(ud, cstr("s1").as_ptr());
    (cbs.provider_stream_close)(ud, cstr("s1").as_ptr()); // idempotent

    // The ADR 0006 fault boundary: the panicking command is caught by
    // the trampoline's in-cdylib `catch_unwind` (the reliable half — a
    // cross-DSO panic is a foreign exception the host cannot catch);
    // the extension is marked faulted and the call returns the
    // [`FAULT_MARKER`] error.
    let r = guarded(|| (cbs.invoke_command)(ud, cstr("boom").as_ptr(), cstr("").as_ptr()));
    assert!(r.is_none(), "the fault marker must trip the host boundary");
    assert!(
        HOST.faulted.load(Ordering::SeqCst),
        "the host must mark the extension faulted"
    );
    // The faulted extension is skipped for the rest of the session —
    // by the host (this) and by the extension itself (even without
    // the host's guard, the trampoline refuses the call):
    let r = guarded(|| (cbs.invoke_command)(ud, cstr("info").as_ptr(), cstr("").as_ptr()));
    assert!(r.is_none(), "a faulted extension is skipped by the host");
    let r = (cbs.invoke_tool)(ud, cstr("echo").as_ptr(), cstr("{} ").as_ptr());
    assert!(
        read(r).contains(FAULT_MARKER),
        "a faulted extension refuses calls even without the host guard"
    );
    // The host itself continues (this code runs after the fault).

    // shutdown + a second init lifecycle: shutdown is idempotent, a
    // re-init works, a version mismatch still fails cleanly.
    (cbs.shutdown)(ud);
    (cbs.shutdown)(ud);
    let (api2, seed_c) = vtable(PI_EXT_CORE_API_VERSION, &seed);
    assert_eq!(unsafe { init(&api2) }, 0, "a re-init after shutdown works");
    let _ = seed_c;
    let cbs2 = HOST
        .callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .expect("install_callbacks (re-init)");
    let ud2 = HOST.user_data.load(Ordering::Acquire);
    let (api_v3, seed_c) = vtable(PI_EXT_CORE_API_VERSION + 2, &seed);
    assert_ne!(
        unsafe { init(&api_v3) },
        0,
        "a version mismatch still fails"
    );
    let _ = seed_c;
    (cbs2.shutdown)(ud2);
}
