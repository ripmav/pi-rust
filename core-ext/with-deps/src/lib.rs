//! The `with-deps` core extension (WP-1215, ADR 0005): the fourth port of
//! the six bridge-matrix examples — the upstream
//! `packages/coding-agent/examples/extensions/with-deps/` (the example
//! extension with its **own npm dependencies**), byte-parity on its
//! observable surface:
//! - tool `parse_duration`, label `Parse Duration`, description
//!   `Parse a human-readable duration string (e.g., '2 days', '1h', '5m') to milliseconds`,
//! - parameters: an object with one required `duration: string`
//!   (`description: "Duration string like '2 days', '1h', '5m'"`),
//! - valid input: one text block `<input> = <milliseconds> milliseconds`
//!   (the original's `${params.duration} = ${ms(params.duration)}
//!   milliseconds`) + `details: {}`; the millisecond value is the f64 the
//!   original's `ms` returns, so `1h` → `1h = 3600000 milliseconds`,
//!   `2 days` → `2 days = 172800000 milliseconds`, `2.5ms` →
//!   `2.5ms = 2.5 milliseconds`;
//! - invalid input: the original's `ms` returns `undefined`, and the
//!   original throws `Error('Invalid duration: "<input>"')` — the port
//!   returns the in-process error convention (`Err` = `isError: true`
//!   tool result, the message as text content):
//!   `Invalid duration: "<input>"`. A missing/non-string `duration` is
//!   the same convention (`parse_duration: missing or non-string
//!   'duration'` — the in-process core rejects it, as `hello` does for a
//!   missing `name`).
//!
//! **The dependency story (the WP's point):** this is the first
//! `core-ext` crate with an external dependency — its `Cargo.toml`
//! declares `humantime` (the npm `ms` stand-in) itself, NOT the
//! workspace root. Core-ext crates are **normal standalone cargo
//! projects**: own dependencies, own tests, own build. The next ports
//! and the scaffolding WP (WP-1217) build on this: a core extension
//! that needs a library declares it in its own manifest like any other
//! crate. The cdylib statically links the dependency (Rust cdylibs
//! bundle their deps) — the packed `libpi-ext-with-deps.<ext>` in the
//! release `core-ext/` payload has no runtime dependency on anything
//! but the loader.
//!
//! The `humantime` ↔ npm `ms` mapping (acceptance inputs are
//! byte-exact; the remaining deltas are documented, per the WP the point
//! is the dependency story, not parser byte-parity):
//! - PARITY (the scenario inputs): `1h`/`90m`/`5m`/`1.5h`/`2 days`/
//!   `0`/`1y` parse to the SAME millisecond values (both count a year as
//!   365.25 days; both accept decimals, spaces and the full unit words),
//!   and garbage (`not-a-duration`) is rejected by BOTH — the SAME
//!   `Invalid duration` error. (`1H` is NOT parity — one of the documented
//!   DELTAS below: `ms` ACCEPTS it, matching unit suffixes
//!   case-insensitively, `1H` = 3600000 — while the port rejects it,
//!   `humantime` being case-sensitive.)
//! - DELTAS (documented, acceptable): `humantime` is more permissive —
//!   multi-component inputs (`1h30m`, `1h 50m`), sub-millisecond units
//!   (`ns`/`us`/`µs` — absent from `ms`'s parse), months (`1M`,
//!   `1month`), `wk`/`wks`, whitespace-padded inputs (`" 1h"` /
//!   `"1h "`, incl. nbsp variants — `ms`'s anchored regex errors,
//!   `humantime` skips the whitespace); and more strict — bare numbers
//!   (`123` = 123 ms in `ms`; an error here), negative values (`-1h`),
//!   leading-dot decimals (`.5s` = 500 in `ms`; an error here),
//!   overflow-sized numbers (e.g. `123456789012345678901234567890s` —
//!   `ms` succeeds as JS f64, e.g. `1.2345678901234569e+32`;
//!   `humantime`'s checked arithmetic errors), and it is
//!   case-SENSITIVE on units (`1H` is an error; `ms` matches
//!   case-insensitively — note `1M` diverges in VALUE: `ms` reads it as
//!   one minute, `humantime` as one month). Same value, different
//!   rendering: inputs ≥ ~1e18 s (e.g. `18446744073709551615s`) render
//!   as JS exponential notation in `ms` (`1.8446744073709552e+22`)
//!   vs Rust f64 Display in the port (`18446744073709552000000`);
//!   sub-nanosecond input (`0.0000000001s` = 0.1 ns) renders
//!   `1.0000000000000001e-7 milliseconds` in `ms` but
//!   `0 milliseconds` in the port (integer-ns division drops the
//!   sub-ns fraction). Empty input: both error, `ms` throws its own
//!   `val is not a non-empty string…` before the `undefined` check.
//!   Inputs >100 chars: `ms` refuses, `humantime` parses.
//!
//! The dlopen test host in `tests/host.rs` runs the same scenario as the
//! unmodified TS original (`parse_duration` `1h` → `1h = 3600000
//! milliseconds`, invalid → `Invalid duration` error — the A/B baseline
//! is `tests/extension_bridge.rs`' `bridge_scenario_end_to_end`, which
//! loads the original `with-deps/` dir through the sidecar); the
//! in-core e2e (loading through the real core) is
//! `tests/core_ext.rs`' D-01.
//!
//! The entry is the ABI symbol `pi_ext_core_init_v2` (see
//! `docs/core-extension-abi.md`).

use pi_ext::core::{PiCoreApi, PI_EXT_CORE_API_VERSION};
use pi_ext::pi::{Extension, Pi, Tool};
use pi_ext::wire::{AgentToolResult, ContentBlock};
use serde_json::{json, Value};

/// The extension state (the WP-1206 pattern: state behind `user_data`)
/// — `with-deps` needs none, it is a stateless tool.
struct WithDeps;

impl Extension for WithDeps {
    fn init(&mut self, pi: &mut Pi) {
        // The `parse_duration` tool (upstream `with-deps/index.ts`).
        pi.register_tool(
            Tool::new(
                "parse_duration",
                "Parse a human-readable duration string (e.g., '2 days', '1h', '5m') to milliseconds",
                pi_ext::pi::schema::object(
                    &[(
                        "duration",
                        pi_ext::pi::schema::string(Some("Duration string like '2 days', '1h', '5m'")),
                    )],
                    &["duration"],
                ),
                |input, _ctx| {
                    Box::pin(async move {
                        // The upstream original rejects a missing/
                        // non-string `duration` (the in-process error
                        // convention — `hello`'s for a missing `name`).
                        let duration = input
                            .get("duration")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "parse_duration: missing or non-string 'duration'".to_string())?;
                        // The original's `ms(params.duration)`: the
                        // milliseconds as an f64 (its `undefined` on
                        // invalid input → the original's throw).
                        let ms = match humantime::parse_duration(duration) {
                            Ok(d) => d.as_secs() as f64 * 1000.0
                                + d.subsec_nanos() as f64 / 1_000_000.0,
                            Err(_) => {
                                // The original's exact throw message.
                                return Err(format!("Invalid duration: \"{duration}\""));
                            }
                        };
                        // The original's exact output + its `details: {}`.
                        Ok(AgentToolResult {
                            content: vec![ContentBlock::Text {
                                text: format!("{duration} = {ms} milliseconds"),
                                text_signature: None,
                            }],
                            details: Some(json!({})),
                            structured_content: None,
                            usage: None,
                            is_error: None,
                            terminate: None,
                        })
                    })
                },
            )
            .with_label("Parse Duration"),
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
    pi_ext::core::init(api, WithDeps)
}
