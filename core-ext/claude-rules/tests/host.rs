//! The dlopen test host for the `claude-rules` core extension
//! (WP-1213, ADR 0005) — the same e2e scenarios as the unmodified TS
//! original, through the WP-1206 core-target ABI: the host `dlopen`s
//! the `claude-rules` cdylib, builds the [`PiCoreApi`] vtable and
//! drives the original's two events: `session_start` (the
//! `<cwd>/.claude/rules` scan + the `ui.notify`) and
//! `before_agent_start` (the `## Project Rules` system-prompt
//! injection).
//!
//! The UI seam is the real one (`src/coreext.rs`): a fire-and-forget
//! `ui_request` (the `notify`) is recorded and answered NULL — the
//! no-UI vtable answer, the same as `CoreHost::ui_request` for
//! non-dialogs. Three init cycles (one per cwd seed) cover the
//! original's observable surface: rules found → the EXACT notify +
//! the byte-for-byte injection; the rules dir ABSENT → no notify, no
//! injection; the rules dir EMPTY → the same (the WP acceptance).
//!
//! The A/B baseline (the unmodified TS original) stays
//! `tests/extension_bridge.rs`' `claude_rules_system_prompt_injection`
//! (the T5 scenario, through the sidecar) — untouched by this WP. The
//! in-core e2e (loading through the real core) is `tests/core_ext.rs`'
//! `claude_rules_*` tests.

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
    events: Mutex::new(Vec::new()),
    callbacks: Mutex::new(None),
    user_data: AtomicPtr::new(std::ptr::null_mut()),
    ui_requests: Mutex::new(Vec::new()),
};

struct Host {
    /// The `on(event)` subscriptions (registration order).
    events: Mutex<Vec<String>>,
    callbacks: Mutex<Option<PiCoreExtCallbacks>>,
    /// The extension state pointer the callbacks were installed with.
    user_data: AtomicPtr<c_void>,
    /// Every `ui_request` the extension sent (verbatim).
    ui_requests: Mutex<Vec<Value>>,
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

/// A `ui_request` (the WP-1210 seam): `claude-rules` only sends
/// fire-and-forget methods (the `notify`) — recorded, answered NULL
/// (the no-UI vtable answer, the same as `CoreHost::ui_request` for
/// non-dialogs). A dialog method would be a port bug; it is recorded
/// and answered NULL too (the extension's no-answer default).
extern "C" fn h_ui_request(_ud: *mut c_void, payload: *const u8) -> *const u8 {
    let req: Value = serde_json::from_str(&read(payload)).unwrap_or(Value::Null);
    HOST.ui_requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(req);
    std::ptr::null()
}

// No-op slots — `claude-rules` never calls these; a call is a host bug.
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

/// The claude-rules cdylib, next to the test binary (or one directory
/// up — the `deps/` layout); built via cargo when `cargo test` did not
/// build it.
fn dylib_path() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    // Cargo names the cdylib after the crate with DASHES AS
    // UNDERSCORES (`libclaude_rules.<ext>` — the crate is
    // `claude-rules`).
    let name = if cfg!(target_os = "macos") {
        "libclaude_rules.dylib"
    } else if cfg!(windows) {
        "claude_rules.dll"
    } else {
        "libclaude_rules.so"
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
        .args(["build", "-p", "claude-rules"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("cargo build of the claude-rules cdylib");
    assert!(
        status.success(),
        "cargo build of the claude-rules cdylib failed"
    );
    for c in &candidates {
        if c.exists() {
            return c.clone();
        }
    }
    panic!("claude-rules cdylib not found after build: {candidates:?}");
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

fn cbs() -> PiCoreExtCallbacks {
    HOST.callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .expect("install_callbacks")
}

/// The `session_start` fan-out line (fire-and-forget — NULL answer).
fn session_start(ud: *mut c_void) {
    let line = json!({ "event": { "type": "session_start", "reason": "startup" } });
    let r = (cbs().on_event)(
        ud,
        cstr("session_start").as_ptr(),
        cstr(&line.to_string()).as_ptr(),
    );
    assert!(r.is_null(), "session_start is fire-and-forget");
}

/// The `before_agent_start` decision line (the wire shape the core
/// sends: the trigger under `event`, the currently rendered prompt as
/// the TOP-LEVEL `systemPrompt` field) → the `data` the decision
/// carries.
fn before_agent_start(ud: *mut c_void, system_prompt: Option<&str>) -> Value {
    let mut line = json!({
        "event": {
            "type": "before_agent_start",
            "messageType": "user",
            "prompt": "hi"
        }
    });
    if let Some(sp) = system_prompt {
        line["systemPrompt"] = json!(sp);
    }
    let r = (cbs().on_event)(
        ud,
        cstr("before_agent_start").as_ptr(),
        cstr(&line.to_string()).as_ptr(),
    );
    assert!(
        !r.is_null(),
        "a subscribed before_agent_start decision must answer"
    );
    serde_json::from_str(&read(r)).unwrap_or_else(|e| panic!("decision is not JSON: {e}"))
}

/// The `## Project Rules` section the original appends for the file
/// list `files` (the byte-for-byte template literal).
fn original_section(files: &[&str]) -> String {
    let list = files
        .iter()
        .map(|f| format!("- .claude/rules/{f}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "\n\n## Project Rules\n\nThe following project rules are available in .claude/rules/:\n\n{list}\n\nWhen working on tasks related to these rules, use the read tool to load the relevant rule files for guidance.\n"
    )
}

fn clear_host() {
    HOST.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    HOST.ui_requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// A project dir with the original T5 fixture's rules file.
fn project_with_rules(tag: &str) -> PathBuf {
    let proj = std::env::temp_dir().join(format!(
        "pi-rust-claude-rules-host-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&proj);
    let rules = proj.join(".claude/rules");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(rules.join("testing.md"), "# Testing\nAlways run tests.\n").unwrap();
    proj
}

#[test]
fn dlopen_host_drives_the_claude_rules_extension() {
    let path = dylib_path();
    let lib = unsafe { Library::new(&path) }.unwrap_or_else(|e| panic!("dlopen {path:?}: {e}"));

    // =================================================================
    // Cycle 1 — the original T5 scenario: one rule file
    // (`testing.md`). The scan notifies with the original's EXACT
    // text, and the injection is the original's template, byte for
    // byte, appended to the current prompt.
    // =================================================================
    let proj = project_with_rules("rules");
    clear_host();
    drive_cycle(
        &lib,
        &json!({ "mode": "print", "cwd": proj.to_string_lossy() }).to_string(),
        || {
            let ud = HOST.user_data.load(Ordering::Acquire);

            // The subscription parity: the original's two `pi.on`s,
            // no tools registered.
            let events = HOST.events.lock().unwrap().clone();
            assert_eq!(
                events,
                vec![
                    "session_start".to_string(),
                    "before_agent_start".to_string()
                ]
            );

            // The scan: ONE notify, the original's exact text + kind.
            session_start(ud);
            let reqs = HOST.ui_requests.lock().unwrap().clone();
            assert_eq!(reqs.len(), 1, "exactly one notify for a non-empty scan");
            assert_eq!(reqs[0]["method"], "notify");
            assert_eq!(reqs[0]["message"], "Found 1 rule(s) in .claude/rules/");
            assert_eq!(reqs[0]["notifyType"], "info");

            // The injection: the byte-for-byte append.
            let data = before_agent_start(ud, Some("BASE PROMPT"));
            assert_eq!(
                data,
                json!({
                    "systemPrompt": "BASE PROMPT".to_string() + &original_section(&["testing.md"])
                })
            );
            // No messages contribution (the original returns the
            // systemPrompt only).
            assert!(data.get("messages").is_none());
        },
    );
    let _ = std::fs::remove_dir_all(&proj);

    // =================================================================
    // Cycle 2 — the rules dir ABSENT: no notify, no injection (the WP
    // acceptance: `no injection when the directory is absent`).
    // =================================================================
    let bare = std::env::temp_dir().join(format!(
        "pi-rust-claude-rules-host-absent-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&bare);
    std::fs::create_dir_all(&bare).unwrap();
    clear_host();
    drive_cycle(
        &lib,
        &json!({ "mode": "print", "cwd": bare.to_string_lossy() }).to_string(),
        || {
            let ud = HOST.user_data.load(Ordering::Acquire);
            session_start(ud);
            assert!(
                HOST.ui_requests.lock().unwrap().is_empty(),
                "no notify when the rules dir is absent"
            );
            // The decision answers the empty object (no
            // `systemPrompt` — the prompt is unchanged).
            let data = before_agent_start(ud, Some("BASE PROMPT"));
            assert_eq!(data, json!({}), "no injection for an absent dir");
        },
    );
    let _ = std::fs::remove_dir_all(&bare);

    // =================================================================
    // Cycle 3 — the rules dir EMPTY (no `.md` files): the same — no
    // notify, no injection.
    // =================================================================
    let empty = std::env::temp_dir().join(format!(
        "pi-rust-claude-rules-host-empty-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&empty);
    std::fs::create_dir_all(empty.join(".claude/rules")).unwrap();
    clear_host();
    drive_cycle(
        &lib,
        &json!({ "mode": "print", "cwd": empty.to_string_lossy() }).to_string(),
        || {
            let ud = HOST.user_data.load(Ordering::Acquire);
            session_start(ud);
            assert!(
                HOST.ui_requests.lock().unwrap().is_empty(),
                "no notify for an empty rules dir"
            );
            let data = before_agent_start(ud, Some("BASE PROMPT"));
            assert_eq!(data, json!({}), "no injection for an empty rules dir");
        },
    );
    let _ = std::fs::remove_dir_all(&empty);

    // =================================================================
    // Cycle 4 — the RECURSIVE walk: a nested rule file is listed with
    // its slash-joined relative path (the bullets are asserted as a
    // SET — the walk order is the OS dirent order, the original's
    // `readdirSync` order, not sorted).
    // =================================================================
    let nested = std::env::temp_dir().join(format!(
        "pi-rust-claude-rules-host-nested-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&nested);
    let rules = nested.join(".claude/rules");
    std::fs::create_dir_all(rules.join("sub")).unwrap();
    std::fs::write(rules.join("testing.md"), "# Testing\nAlways run tests.\n").unwrap();
    std::fs::write(rules.join("sub/nested.md"), "# Nested\n").unwrap();
    std::fs::write(rules.join("notes.txt"), "not a rule").unwrap();
    clear_host();
    drive_cycle(
        &lib,
        &json!({ "mode": "print", "cwd": nested.to_string_lossy() }).to_string(),
        || {
            let ud = HOST.user_data.load(Ordering::Acquire);
            session_start(ud);
            let reqs = HOST.ui_requests.lock().unwrap().clone();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0]["message"], "Found 2 rule(s) in .claude/rules/");
            let data = before_agent_start(ud, Some("BASE"));
            let sp = data["systemPrompt"].as_str().unwrap_or("");
            assert!(sp.starts_with("BASE\n\n## Project Rules\n\n"), "{sp}");
            assert!(sp.contains("- .claude/rules/testing.md\n"), "{sp}");
            assert!(sp.contains("- .claude/rules/sub/nested.md\n"), "{sp}");
            assert!(!sp.contains("notes.txt"), "{sp}");
            assert!(
                sp.ends_with(
                    "\n\nWhen working on tasks related to these rules, use the read tool to load the relevant rule files for guidance.\n"
                ),
                "{sp}"
            );
        },
    );
    let _ = std::fs::remove_dir_all(&nested);
}
