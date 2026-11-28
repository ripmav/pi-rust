# pi-ext core target — dlopen test host

Test files: `examples/pi-ext-core-example/tests/host.rs` (integration,
`dlopen`s `libpi_ext_core_example.so` and drives it as the host;
Linux — `dlopen` is the ADR 0006 CI gate)
Issue: WP-1206 (`docs/roadmap/m12-rust-extension-platform/wp-1206-pi-ext-core-target.md`)

| ID   | Scenario                                    | Input / setup                                   | Expected result                                                                    | Test name                          |
| ---- | ------------------------------------------- | ----------------------------------------------- | ---------------------------------------------------------------------------------- | ---------------------------------- |
| T-01 | ABI version mismatch → clean init failure   | host `abi_version = 2`, extension is v1         | `init` returns 0, logged, no crash                                                 | `dlopen_host_drives_the_example_extension` |
| T-02 | Init success + ready catalog                | `pi_ext_core_init_v1(api)` on the example cdylib | returns 1; catalog: 2 tools, 3 commands, 1 flag, 1 shortcut, 1 provider, 1 event, 1 MCP forward | `dlopen_host_drives_the_example_extension` |
| T-03 | Init-time vtable calls                      | extension calls `get_flag`/`ui_request` during `init` | host answers via the vtable; values reach the extension                           | `dlopen_host_drives_the_example_extension` |
| T-04 | Tool round-trip (incl. nested)              | `invoke_tool("echo")`, `invoke_tool("nested")` (calls `pi.execute_tool`) | JSON input → JSON result; nested call round-trips through the host                 | `dlopen_host_drives_the_example_extension` |
| T-05 | Command round-trip (incl. UI dialogs)      | `invoke_command("info")`, `invoke_command("ui")` (dialogs + fire-and-forget notify) | command return JSON (flag value, cwd, model); `ui_request` dialogs round-trip; notify recorded | `dlopen_host_drives_the_example_extension` |
| T-06 | Event decision                              | `on_event("tool_call", …)`                      | decision `result_json` returned; fire-and-forget events return NULL                | `dlopen_host_drives_the_example_extension` |
| T-07 | Provider stream                             | `provider_stream_open` + `next` + `close`       | ack `streamId`; events incl. terminal `Done`; NULL after; close frees state        | `dlopen_host_drives_the_example_extension` |
| T-08 | Fault boundary (panicking command)          | `invoke_command("boom")` (handler panics)       | caught in-cdylib; `extension faulted` error; extension + host mark faulted; further calls skipped; host continues | `dlopen_host_drives_the_example_extension` |
| T-09 | Shutdown + re-init                          | `shutdown()` then `init` with fresh `user_data` | clean shutdown; re-init succeeds and the catalog is present again                  | `dlopen_host_drives_the_example_extension` |
| T-10 | Version mismatch after re-init              | `abi_version = 3` on the second init            | returns 0 (clean failure)                                                          | `dlopen_host_drives_the_example_extension` |

In-crate unit tests (`pi-ext/src/core.rs::tests`): init lifecycle with a
stub vtable (version mismatch / panicking `init` / success / double init /
NULL api) and the C-string boundary helpers.
