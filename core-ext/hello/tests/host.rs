//! The dlopen test host for the `hello` core extension (WP-1209,
//! ADR 0005) — the same e2e scenario as the unmodified TS original,
//! through the WP-1206 core-target ABI: the host `dlopen`s the `hello`
//! cdylib, builds the [`PiCoreApi`] vtable, runs
//! `pi_ext_core_init_v2`, asserts the registered tool matches
//! `hello.ts` field for field, and calls the tool with a name —
//! `extension_tool_call` with `{"name": "bridge"}` must return exactly
//! `Hello, bridge!` (the `hello` step of `tests/extension_bridge.rs`'
//! `bridge_scenario_end_to_end`, which runs the original `hello.ts`
//! through the sidecar — the A/B baseline; the in-core e2e arrives
//! with WP-1210).
//!
//! The host surface is the minimal one `hello` uses (tool registration
//! and the callback install); every other vtable slot is a no-op — a
//! call into one is a host bug for this test.

use libloading::{Library, Symbol};
use pi_ext::core::{PiCoreApi, PiCoreExtCallbacks, PI_EXT_CORE_API_VERSION};
use serde_json::{json, Value};
use std::ffi::{c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::Mutex;

type InitFn = unsafe extern "C" fn(*const PiCoreApi) -> i32;

// =====================================================================
// host state (what the vtable functions record)
// =====================================================================

static HOST: Host = Host {
    tools: Mutex::new(Vec::new()),
    callbacks: Mutex::new(None),
    user_data: AtomicPtr::new(std::ptr::null_mut()),
};

struct Host {
    /// The `ready.tools` entries, verbatim (registration order).
    tools: Mutex<Vec<Value>>,
    callbacks: Mutex<Option<PiCoreExtCallbacks>>,
    /// The extension state pointer the callbacks were installed with.
    user_data: AtomicPtr<c_void>,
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
// the host vtable (the used slots + no-op stubs for the rest)
// =====================================================================

extern "C" fn h_register_tool(_ud: *mut c_void, payload: *const u8) {
    let v: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    HOST.tools.lock().unwrap_or_else(|e| e.into_inner()).push(v);
}

extern "C" fn h_install_callbacks(ud: *mut c_void, cbs: *const PiCoreExtCallbacks) {
    // SAFETY: the extension keeps the table valid (a static in the
    // cdylib).
    *HOST.callbacks.lock().unwrap_or_else(|e| e.into_inner()) = Some(unsafe { *cbs });
    HOST.user_data.store(ud, Ordering::Release);
}

// No-op slots — `hello` never calls these; a call is a host bug.
extern "C" fn h_on(_ud: *mut c_void, _name: *const u8) {}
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
extern "C" fn h_ui_request(_ud: *mut c_void, _payload: *const u8) -> *const u8 {
    std::ptr::null()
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

/// The hello cdylib, next to the test binary (or one directory up —
/// the `deps/` layout); built via cargo when `cargo test` did not
/// build it.
fn dylib_path() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let name = if cfg!(target_os = "macos") {
        "libhello.dylib"
    } else if cfg!(target_os = "windows") {
        "hello.dll"
    } else {
        "libhello.so"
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
        .args(["build", "-p", "hello"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("cargo build of the hello cdylib");
    assert!(status.success(), "cargo build of the hello cdylib failed");
    for c in &candidates {
        if c.exists() {
            return c.clone();
        }
    }
    panic!("hello cdylib not found after build: {candidates:?}");
}

#[test]
fn dlopen_host_drives_the_hello_extension() {
    let path = dylib_path();
    let lib = unsafe { Library::new(&path) }.unwrap_or_else(|e| panic!("dlopen {path:?}: {e}"));
    let entry: Symbol<InitFn> =
        unsafe { lib.get(b"pi_ext_core_init_v2\0") }.expect("the ABI entry symbol");
    let init = *entry;

    let seed = json!({ "mode": "json", "cwd": "/tmp/hello" }).to_string();
    let (api, seed_c) = vtable(&seed);
    assert_eq!(unsafe { init(&api) }, 0, "init must succeed");
    let _ = seed_c; // keep the string alive (it outlives the call)

    // The `ready` snapshot: exactly one tool, field-for-field parity
    // with `hello.ts` (name, label, description, parameters — the
    // TypeBox `Type.Object({ name: Type.String({…}) })` is one
    // required `name: string`).
    let tools = HOST.tools.lock().unwrap().clone();
    assert_eq!(tools.len(), 1, "exactly one tool registered");
    assert_eq!(
        tools[0],
        json!({
            "name": "hello",
            "label": "Hello",
            "description": "A simple greeting tool",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Name to greet" }
                },
                "required": ["name"]
            }
        })
    );

    let cbs = HOST
        .callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .expect("install_callbacks");
    let ud = HOST.user_data.load(Ordering::Acquire);
    assert!(!ud.is_null());

    // The e2e scenario (the unmodified original's `extension_tool_call`
    // step, name `bridge`): the result must be `hello.ts`'s, byte for
    // byte — the one text block + the `details` it also returns.
    let r = (cbs.invoke_tool)(
        ud,
        cstr("hello").as_ptr(),
        cstr(&json!({ "name": "bridge" }).to_string()).as_ptr(),
    );
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(
        v,
        json!({
            "content": [{ "type": "text", "text": "Hello, bridge!" }],
            "details": { "greeted": "bridge" }
        })
    );

    // The validation error path (the upstream original rejects a
    // missing `name` — the port must not greet nobody): an `isError`
    // tool result (the in-process error convention), and the
    // extension survives the error call.
    let r = (cbs.invoke_tool)(ud, cstr("hello").as_ptr(), cstr("{}").as_ptr());
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(
        v,
        json!({
            "content": [{ "type": "text", "text": "hello: missing or non-string 'name'" }],
            "isError": true
        })
    );
    // Still alive: the happy call works again.
    let r = (cbs.invoke_tool)(
        ud,
        cstr("hello").as_ptr(),
        cstr(&json!({ "name": "again" }).to_string()).as_ptr(),
    );
    let v: Value = serde_json::from_str(&read(r)).unwrap();
    assert_eq!(
        v,
        json!({
            "content": [{ "type": "text", "text": "Hello, again!" }],
            "details": { "greeted": "again" }
        })
    );

    // Teardown (idempotent).
    (cbs.shutdown)(ud);
    (cbs.shutdown)(ud);
}
