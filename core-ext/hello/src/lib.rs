//! The `hello` core extension (WP-1209, ADR 0005): the first port of
//! the six bridge-matrix examples — the upstream
//! `packages/coding-agent/examples/extensions/hello.ts`, byte-parity on
//! its observable surface:
//! - tool `hello`, label `Hello`, description `A simple greeting tool`,
//! - parameters: an object with one required `name: string`
//!   (`description: "Name to greet"`),
//! - result: one text block `Hello, <name>!` + `details: { greeted: <name> }`;
//!   a missing/non-string `name` is an `isError` tool result with the
//!   message `hello: missing or non-string 'name'` (the upstream
//!   in-process core rejects it — zod required; the in-process error
//!   convention).
//!
//! The smallest end-to-end proof of the core chain (cdylib → `pi-ext`
//! core target → dlopen); the dlopen test host in `tests/host.rs` runs
//! the same scenario as the unmodified TS original
//! (`extension_tool_call` → `Hello, <name>!` — the `hello` step of
//! `tests/extension_bridge.rs`' `bridge_scenario_end_to_end`, the A/B
//! baseline). The in-core e2e (loading through the real core) arrives
//! with WP-1210.
//!
//! The entry is the ABI symbol `pi_ext_core_init_v2` (see
//! `docs/core-extension-abi.md`).

use pi_ext::core::{PiCoreApi, PI_EXT_CORE_API_VERSION};
use pi_ext::pi::{Extension, Pi, Tool};
use pi_ext::wire::{AgentToolResult, ContentBlock};
use serde_json::{json, Value};

/// The extension state (the WP-1206 pattern: state behind `user_data`)
/// — `hello` needs none, it is a stateless tool.
struct Hello;

impl Extension for Hello {
    fn init(&mut self, pi: &mut Pi) {
        // The `hello` tool (upstream `hello.ts`).
        pi.register_tool(
            Tool::new(
                "hello",
                "A simple greeting tool",
                pi_ext::pi::schema::object(
                    &[("name", pi_ext::pi::schema::string(Some("Name to greet")))],
                    &["name"],
                ),
                |input, _ctx| {
                    Box::pin(async move {
                        // The upstream original rejects a missing/
                        // non-string `name` (zod required) — greeting
                        // nobody is not a success.
                        let name = input
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "hello: missing or non-string 'name'".to_string())?;
                        Ok(AgentToolResult {
                            content: vec![ContentBlock::Text {
                                text: format!("Hello, {name}!"),
                                text_signature: None,
                            }],
                            details: Some(json!({ "greeted": name })),
                            structured_content: None,
                            usage: None,
                            is_error: None,
                            terminate: None,
                        })
                    })
                },
            )
            .with_label("Hello"),
        );
    }
}

/// The ABI entry (v1).
///
/// # Safety
/// The host must pass a NULL or valid `PiCoreApi` it keeps valid for the
/// init call (the `pi_ext::core::init` contract).
#[no_mangle]
pub unsafe extern "C" fn pi_ext_core_init_v2(api: *const PiCoreApi) -> i32 {
    debug_assert_eq!(PI_EXT_CORE_API_VERSION, 2);
    // SAFETY: the caller's contract (see the `# Safety` section).
    pi_ext::core::init(api, Hello)
}
