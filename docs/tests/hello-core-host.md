# hello core extension — dlopen test host

Test files: `core-ext/hello/tests/host.rs` (integration,
`dlopen`s `libhello.so` — the `core-ext/hello` cdylib — and drives it
as the host through the WP-1206 core-target ABI; the same e2e scenario
as the unmodified TS original: `extension_tool_call` →
`Hello, <name>!`)
Issue: WP-1209 (`docs/roadmap/m12-rust-extension-platform/wp-1209-port-hello.md`)

| ID   | Scenario                                    | Input / setup                                                                                                    | Expected result                                                                                                                                       | Test name                                 |
| ---- | ------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------- |
| T-01 | Init + tool registration parity             | `pi_ext_core_init_v2(api)` on the hello cdylib                                                                   | returns 0; exactly ONE registered tool, field-for-field parity with `hello.ts`: name `hello`, label `Hello`, description `A simple greeting tool`, parameters one required `name: string` (`description: "Name to greet"`) | `dlopen_host_drives_the_hello_extension`  |
| T-02 | Tool round-trip (the original's e2e step)   | `invoke_tool("hello", { "name": "bridge" })` — the `hello` step of `bridge_scenario_end_to_end` (`{"name": "bridge"}` → `Hello, bridge!`) | the result JSON is the TS original's, byte for byte: one text block `Hello, bridge!` + `details: { greeted: "bridge" }`                                 | `dlopen_host_drives_the_hello_extension`  |
| T-04 | Validation error + survival                 | `invoke_tool("hello", {})` (missing `name`), then `invoke_tool("hello", { "name": "again" })`                                             | first call = an `isError` tool result (text = the validation message; the upstream original rejects a missing `name` — no greeting nobody); the extension survives — the second call returns `Hello, again!` + `details`                   | `dlopen_host_drives_the_hello_extension`  |
| T-05 | Shutdown                                    | `shutdown()` twice                                                                                               | idempotent, clean teardown                                                                                                                            | `dlopen_host_drives_the_hello_extension`  |

The host is the minimal surface `hello` uses (tool registration + the
callback install); every other vtable slot is a no-op — a call into one
is a host bug for this test. The A/B baseline (the unmodified TS
original) stays `tests/extension_bridge.rs`'
`bridge_scenario_end_to_end` (the `hello` step, through the sidecar) —
untouched by this WP. The in-core e2e (loading through the real core)
arrives with WP-1210.
