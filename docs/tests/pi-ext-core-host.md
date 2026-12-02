# pi-ext core target — dlopen test host

Test files: `examples/pi-ext-core-example/tests/host.rs` (integration,
`dlopen`s `libpi_ext_core_example.so` and drives it as the host;
Linux — `dlopen` is the ADR 0006 CI gate)
Issue: WP-1206 (`docs/roadmap/m12-rust-extension-platform/wp-1206-pi-ext-core-target.md`)

| ID   | Scenario                                           | Input / setup                                                                                 | Expected result                                                                                                        | Test name                                  |
| ---- | -------------------------------------------------- | --------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- | ------------------------------------------ |
| T-01 | ABI version mismatch → clean init failure          | host `abi_version = 2`, extension is v1                                                       | `init` returns non-zero (1), logged, no crash                                                                          | `dlopen_host_drives_the_example_extension` |
| T-02 | Init success + ready catalog                       | `pi_ext_core_init_v1(api)` on the example cdylib                                              | returns 0; catalog: 2 tools, 4 commands (`info`, `ui`, `pane`, `boom`), 1 flag, 1 shortcut, 1 provider, 1 event, 1 MCP | `dlopen_host_drives_the_example_extension` |
| T-03 | Init-time vtable calls                             | extension calls `get_flag`/`ui_request` during `init`                                         | host answers via the vtable; values reach the extension                                                                 | `dlopen_host_drives_the_example_extension` |
| T-04 | Tool round-trip (incl. nested)                     | `invoke_tool("echo")`, `invoke_tool("nested")` (calls `pi.execute_tool`); `invoke_tool("echo", {})` (missing `msg`)                                                              | JSON input → JSON result; nested call round-trips through the host; missing `msg` → an `isError` tool result                                                                                                                         | `dlopen_host_drives_the_example_extension` |
| T-05 | Command round-trip (incl. UI dialogs)              | `invoke_command("info")`, `invoke_command("ui")` (dialogs + fire-and-forget notify)           | command return JSON (flag value, cwd, model); `ui_request` dialogs round-trip; notify recorded                          | `dlopen_host_drives_the_example_extension` |
| T-06 | Event decision                                     | `on_event("tool_call", …)`                                                                    | decision `data` JSON returned (e.g. `tool_call` → `{"result":…, "input":…}`); fire-and-forget events return NULL        | `dlopen_host_drives_the_example_extension` |
| T-07 | Provider stream                                    | `provider_stream_open` + `next` + `close`                                                     | ack `streamId`; events incl. terminal `Done`; NULL after; close frees state                                             | `dlopen_host_drives_the_example_extension` |
| T-08 | Fault boundary (panicking command)                 | `invoke_command("boom")` (handler panics)                                                     | caught in-cdylib (the `catch_unwind` payload — no process-global hook); `extension faulted` error; extension + host mark faulted; further calls skipped; host continues | `dlopen_host_drives_the_example_extension` |
| T-09 | Shutdown + re-init                                 | `shutdown()` then re-`init` on the same library                                               | clean shutdown; re-init succeeds (fresh state + fresh `user_data` pointer) and the catalog is present again            | `dlopen_host_drives_the_example_extension` |
| T-10 | Version mismatch after re-init                     | `abi_version = 3` on the second init                                                          | returns non-zero (1) (clean failure)                                                                                   | `dlopen_host_drives_the_example_extension` |
| T-11 | `ui.custom` pane — open on the first host call     | `invoke_command("pane")`; the component's first host call is `next_key` (before any `update`); the host pumps the key from a thread other than the one blocked in the trampoline | the shared lazy-open opens the pane on `next_key` (stdio semantics — the old core "pane gone" divergence is gone): host sees the first `pane_update` (the open), the pane resolves with the pumped key, `pane_close` on `done` | `dlopen_host_drives_the_example_extension` |
| T-12 | `ui.custom` pane — capability timeout              | `invoke_command("pane", "hang")` (a hung component); the seed's `paneTimeoutMs = 400`         | the extension enforces the timeout itself (the host thread blocked in the trampoline cannot): resolves to the default (`null`) and the opened pane is closed | `dlopen_host_drives_the_example_extension` |

In-crate unit tests (`pi-ext/src/core.rs::tests`): init lifecycle with a
stub vtable (version mismatch / panicking `init` / success / double
init / NULL api) — incl. the no-leak pin: a panicking `init` tears down
the partially-created state (the tokio runtime's worker threads exit;
the thread count is compared min-over-window against the baseline,
Linux) — and the C-string boundary helpers.

Doc/code drift guard (`pi-ext/tests/abi_doc.rs`): the `PiCoreApi` /
`PiCoreExtCallbacks` field listings in `docs/core-extension-abi.md`
(field names, order) match the `#[repr(C)]` definitions in
`pi-ext/src/core.rs` — the dlopen host above remains the live layout
check (both structs built by value against the real `.so`).
