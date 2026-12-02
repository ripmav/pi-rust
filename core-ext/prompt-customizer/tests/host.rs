//! The dlopen test host for the `prompt-customizer` core extension
//! (WP-1214, ADR 0005) — the same e2e scenarios as the unmodified TS
//! original, through the WP-1206 core-target ABI: the host `dlopen`s
//! the `prompt-customizer` cdylib, builds the [`PiCoreApi`] vtable and
//! drives the original's single event: `before_agent_start` (the
//! `systemPromptOptions` read + the `sections.tool_guidance`
//! set/delete).
//!
//! The original's observable surface is one handler, stateless:
//! FRESH options in → the exact guidance lines out (SET), nothing
//! applies → the section DELETE. The init cycles pin: the full
//! tool→line map byte-for-byte (read, bash, edit, write + the skills
//! line, in the original's order); a partial selection (only that
//! tool's lines, original order); the DELETE (nothing applies —
//! absent/empty tools + skills, and a command with no
//! `systemPromptOptions` at all); and the per-turn freshness (the
//! same init answers differently for different options in either
//! order — no session cache, the original's re-compute from the
//! fresh `event.systemPromptOptions`).
//!
//! The A/B baseline (the unmodified TS original) stays
//! `tests/extension_bridge.rs`'
//! `before_agent_start_system_prompt_options` (through the sidecar)
//! — untouched by this WP. The in-core e2e (loading through the real
//! core) is `tests/core_ext.rs`' `prompt_customizer_*` tests.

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
};

struct Host {
    /// The `on(event)` subscriptions (registration order).
    events: Mutex<Vec<String>>,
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

/// A `ui_request` — `prompt-customizer` sends none; a call is a port
/// bug. Recorded nowhere, answered NULL (the no-UI vtable answer).
extern "C" fn h_ui_request(_ud: *mut c_void, _payload: *const u8) -> *const u8 {
    std::ptr::null()
}

// No-op slots — `prompt-customizer` never calls these; a call is a
// host bug.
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

/// The prompt-customizer cdylib, next to the test binary (or one
/// directory up — the `deps/` layout); built via cargo when
/// `cargo test` did not build it.
fn dylib_path() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    // Cargo names the cdylib after the crate with DASHES AS
    // UNDERSCORES (`libprompt_customizer.<ext>` — the crate is
    // `prompt-customizer`).
    let name = if cfg!(target_os = "macos") {
        "libprompt_customizer.dylib"
    } else if cfg!(windows) {
        "prompt_customizer.dll"
    } else {
        "libprompt_customizer.so"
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
        .args(["build", "-p", "prompt-customizer"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("cargo build of the prompt-customizer cdylib");
    assert!(
        status.success(),
        "cargo build of the prompt-customizer cdylib failed"
    );
    for c in &candidates {
        if c.exists() {
            return c.clone();
        }
    }
    panic!("prompt-customizer cdylib not found after build: {candidates:?}");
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

/// The `before_agent_start` decision line (the wire shape the core
/// sends: the trigger under `event`, the currently rendered prompt as
/// the TOP-LEVEL `systemPrompt` field, the options snapshot as the
/// TOP-LEVEL `systemPromptOptions` field) → the `data` the decision
/// carries.
fn before_agent_start(
    ud: *mut c_void,
    system_prompt: Option<&str>,
    options: Option<Value>,
) -> Value {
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
    if let Some(o) = options {
        line["systemPromptOptions"] = o;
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

/// The `tool_guidance` the original builds for the given tools/skills
/// (the byte-for-byte tool→line map) — `None` = the original would
/// delete the section (nothing applies).
fn expected_guidance(tools: &[&str], skills: &[&str]) -> Option<String> {
    let has = |t: &str| tools.contains(&t);
    let mut rules: Vec<String> = Vec::new();
    if has("read") {
        rules.push("- Use `read` for file contents; it supports text and images.".into());
        rules.push("- For large files, use `offset` and `limit` to read in chunks.".into());
    }
    if has("bash") {
        rules.push("- Use `bash` for file operations such as `ls`, `find`, and `grep`.".into());
    }
    if has("edit") {
        rules.push(
            "- Use `edit` for precise text replacements that match existing content exactly."
                .into(),
        );
    }
    if has("write") {
        rules
            .push("- Use `write` to create new files or replace existing files completely.".into());
    }
    if !skills.is_empty() {
        rules.push(format!("- Available skills: {}.", skills.join(", ")));
    }
    if rules.is_empty() {
        None
    } else {
        Some(rules.join("\n"))
    }
}

/// Assert the decision is exactly the section SET (the byte-for-byte
/// guidance) or the DELETE (`null`) the original produces.
fn assert_section(data: &Value, guidance: Option<&str>) {
    let expected = match guidance {
        Some(g) => json!({ "tool_guidance": g }),
        None => json!({ "tool_guidance": null }),
    };
    assert_eq!(
        data,
        &json!({ "sections": expected }),
        "the original's exact section change (set or delete)"
    );
    // No messages / no prompt rewrite (the original returns nothing
    // but the section mutation).
    assert!(data.get("messages").is_none());
    assert!(data.get("systemPrompt").is_none());
}

#[test]
fn dlopen_host_drives_the_prompt_customizer_extension() {
    let path = dylib_path();
    let lib = unsafe { Library::new(&path) }.unwrap_or_else(|e| panic!("dlopen {path:?}: {e}"));

    // =================================================================
    // Cycle 1 — the original's full scenario: all four built-in tools
    // + two skills. The guidance is the original's EXACT lines (the
    // tool→line map, the order, the backticks) and the section is
    // SET.
    // =================================================================
    HOST.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    drive_cycle(
        &lib,
        &json!({ "mode": "print", "cwd": "/tmp" }).to_string(),
        || {
            let ud = HOST.user_data.load(Ordering::Acquire);

            // The subscription parity: the original's one `pi.on`,
            // no tools registered.
            let events = HOST.events.lock().unwrap().clone();
            assert_eq!(events, vec!["before_agent_start".to_string()]);

            let full = json!({
                "cwd": "/tmp",
                "selectedTools": ["read", "bash", "edit", "write"],
                "skills": [
                    { "name": "alpha", "description": "a" },
                    { "name": "beta", "description": "b" }
                ],
                "sections": {}
            });
            let data = before_agent_start(ud, Some("BASE PROMPT"), Some(full.clone()));
            assert_section(
                &data,
                expected_guidance(&["read", "bash", "edit", "write"], &["alpha", "beta"])
                    .as_deref(),
            );

            // The per-turn freshness, at the ABI level: the SAME init
            // answers differently for different options, in either
            // order (the original re-computes from the FRESH
            // `event.systemPromptOptions` every turn — the stateless
            // read follows the options; there is no session cache to
            // latch on).
            let none = json!({ "cwd": "/tmp", "selectedTools": [], "skills": [], "sections": {} });
            let data = before_agent_start(ud, Some("BASE PROMPT"), Some(none));
            assert_section(&data, None);
            let data = before_agent_start(ud, Some("BASE PROMPT"), Some(full.clone()));
            assert_section(
                &data,
                expected_guidance(&["read", "bash", "edit", "write"], &["alpha", "beta"])
                    .as_deref(),
            );
        },
    );

    // =================================================================
    // Cycle 2 — a PARTIAL selection (only `write`, out of the
    // original's order): only that tool's line, and no skills line
    // (the original's `skills.length > 0` guard).
    // =================================================================
    drive_cycle(
        &lib,
        &json!({ "mode": "print", "cwd": "/tmp" }).to_string(),
        || {
            let ud = HOST.user_data.load(Ordering::Acquire);
            let partial = json!({
                "cwd": "/tmp",
                "selectedTools": ["write"],
                "skills": [],
                "sections": {}
            });
            let data = before_agent_start(ud, Some("BASE"), Some(partial));
            assert_section(&data, expected_guidance(&["write"], &[]).as_deref());
        },
    );

    // =================================================================
    // Cycle 3 — the DELETE (the WP acceptance: "section absent when
    // nothing applies"): no matching tools, no skills — and a
    // command without the `systemPromptOptions` field at all. The
    // original's `delete options.sections.tool_guidance` crosses as
    // the `null` value.
    // =================================================================
    drive_cycle(
        &lib,
        &json!({ "mode": "print", "cwd": "/tmp" }).to_string(),
        || {
            let ud = HOST.user_data.load(Ordering::Acquire);
            let empty = json!({
                "cwd": "/tmp",
                "selectedTools": [],
                "skills": [],
                "sections": {}
            });
            let data = before_agent_start(ud, Some("BASE"), Some(empty));
            assert_section(&data, None);
            // Absent `selectedTools`/`skills` keys (the `?.` guards):
            let bare = json!({ "cwd": "/tmp", "sections": {} });
            let data = before_agent_start(ud, Some("BASE"), Some(bare));
            assert_section(&data, None);
            // No `systemPromptOptions` at all:
            let data = before_agent_start(ud, Some("BASE"), None);
            assert_section(&data, None);
        },
    );
}
