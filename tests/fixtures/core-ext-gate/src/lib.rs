//! WP-1211 (E1S3) test fixture: a core-extension cdylib for the
//! mixed-session e2e. It registers NO tools and subscribes ONLY to the
//! `tool_call` decision event, so the in-process (core) slot is the first
//! decision source with an observable opinion:
//!
//! - `input.gate == "block"` → block with a core-extension-only reason
//!   (the first-block-wins half: the later sidecar/peer transforms must
//!   never be applied once this blocks);
//! - anything else → `None` (the core passes, so the sidecar's transform
//!   threads through and the user peer's null contributes nothing — the
//!   WP-1207 combination rule).
//!
//! The entry is the ABI symbol `pi_ext_core_init_v1` (see
//! `docs/core-extension-abi.md`).

use pi_ext::core::{PiCoreApi, PI_EXT_CORE_API_VERSION};
use pi_ext::pi::{Extension, ExtensionContext, Pi, ToolCallEvent, ToolCallEventResult};
use serde_json::Value;

struct Gate;

impl Extension for Gate {
    fn events(&self) -> Vec<&'static str> {
        vec!["tool_call"]
    }

    fn on_tool_call(
        &self,
        _pi: &Pi,
        event: &ToolCallEvent,
        _ctx: &ExtensionContext,
    ) -> Option<ToolCallEventResult> {
        (event.input.get("gate").and_then(Value::as_str) == Some("block")).then_some(
            ToolCallEventResult {
                block: Some(true),
                reason: Some("core gate blocks (in-process core extension)".into()),
                terminate: None,
            },
        )
    }
}

/// The ABI entry (v1).
///
/// # Safety
/// The host must pass a NULL or valid `PiCoreApi` it keeps valid for the
/// init call (the `pi_ext::core::init` contract).
#[no_mangle]
pub unsafe extern "C" fn pi_ext_core_init_v1(api: *const PiCoreApi) -> i32 {
    debug_assert_eq!(PI_EXT_CORE_API_VERSION, 1);
    // SAFETY: the caller's contract (see the `# Safety` section).
    pi_ext::core::init(api, Gate)
}
