# In-core core-extension e2e (WP-1210)

Test files: `tests/core_ext.rs` (integration — the real binary, the real
`core-ext/hello` cdylib packed into a `core-ext/` layout)
Issue: WP-1210 (`docs/roadmap/m12-rust-extension-platform/wp-1210-core-ext-loading.md`)

| ID   | Scenario                                  | Input / setup                                                                                                                        | Expected result                                                                                                                                     | Test name                                      |
| ---- | ----------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------- |
| T-01 | The `hello` e2e through the real core     | `cargo build -p hello` cdylib packed as `core-ext/libpi-ext-hello.<ext>` + valid manifest; scenario fake model calls the `hello` tool with `{"name":"bridge"}`; `PI_RUST_CORE_EXT_DIR` set, clean project dir (no TS extension) | exit 0; startup report `core extension hello loaded: 1 tool(s)` on stderr; exactly one `hello` toolResult in the session file with content `Hello, bridge!` and `isError: false` (the in-process dispatch: registry → `CoreExtHost::execute_tool` → the agent's `execute_tool_call`) | `hello_e2e_through_the_real_core`              |
| T-02 | A Rust-only run spawns NO Node process    | same packed dir + scenario; `PI_RUST_NODE` points at a fake node script that writes a marker file if invoked                                                                 | exit 0; the marker file does NOT exist (no Node process was spawned — no TS extension discovered, the only extension work is the in-core hello); stderr carries the `Rust-only run (no TS extensions)` report; the in-core `hello` tool still returns `Hello, bridge!` | `rust_only_run_spawns_no_node`                 |
| T-03 | A faulted library is skipped, others work | packed dir with `libpi-ext-broken.<ext>` (a rustc raw-ABI stub whose `pi_ext_core_init_v1` returns 1) + the real hello; manifest lists both with valid shas; `broken` sorts first (name order)     | exit 0; the report shows `core extension broken … init failed … skipped` AND `core extension hello loaded: 1 tool(s)` (the session continues past the fault); the `hello` tool call still returns `Hello, bridge!`                                    | `faulted_library_is_skipped_and_others_continue` |
| T-04 | A sha256 mismatch refuses the library     | the real hello packed, but the manifest carries a wrong sha256 (`000…0`)                                                                                                       | the run exits non-zero (the model script calls the now-absent `hello` tool → the typed model-script error); the report shows `sha256 mismatch … refused`; NO `core extension hello loaded` line (nothing loads silently)                                  | `sha256_mismatch_refuses_the_library`          |
| T-05 | A set-but-broken `PI_RUST_CORE_EXT_DIR` is not silent (WP-1210 bug fix 3) | the env var points at a nonexistent dir; clean project cwd (no `core-ext/` anywhere the discovery can find) + a one-message scenario | exit 0 (the run continues — the normal discovery proceeds, finds nothing here, no core extensions); ONE diagnostic on stderr: `PI_RUST_CORE_EXT_DIR=… is not a directory — no core extensions loaded` (before the fix a broken override silently yielded an empty registry with zero diagnostics) | `broken_core_ext_dir_override_logs_and_run_continues` |

Regression net: the existing suites stay green — `src/bridge.rs` (the
N-peer runtime, the peer paths unchanged), `tests/extension_bridge.rs`
(the sidecar e2e), the `pi-ext` unit suite incl. the host loader
(`docs/tests/pi-ext-host.md`), and the release smoke (the packed
`core-ext/` dlopens in the staged artifact — `.github/workflows/release.yml`).
Test-hygiene note (WP-1210 bug fix 3): the four `packed_hello` e2e tests
run in parallel and each ensured the `hello` cdylib with its own
`cargo build -p hello` child into the shared target dir — a sibling
cargo mid-rebuild could hold the cdylib away from `target/debug` (CI
flake, run 46326463170); the ensure-build is now serialized on a
process lock with one retry.
