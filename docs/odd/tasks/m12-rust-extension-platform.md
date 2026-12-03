# M12 — Rust extension platform (Epic E1)

Implementation plan for [Epic E1](../../epics.md) (native Rust extension
interface & framework). Design contract: [ADR 0001](../../adr/0001-rust-extensions-as-bridge-subprocesses.md)–[ADR 0006](../../adr/0006-core-extensions-load-in-process-as-so.md),
target state in [architecture.md](../../architecture.md). One file per task
under
[roadmap/m12-rust-extension-platform/](../../roadmap/m12-rust-extension-platform/)
(WP-1201–1217, repo convention).

## Specs

- S1 (epic requirement, user 2026-11-21): Rust extension interface beside the
  sidecar; new extensions in Rust, old ones ported; framework for easy
  creating extensions. The sidecar stays (TS path unchanged).
- S2 (design): ADRs 0001–0006 are binding — user extensions = bridge-v6
  subprocesses (isolation), full 1:1 API mirror, `pi-ext` workspace crate,
  shared discovery + WP-1102 trust, six ports as core extensions, core
  extensions in-process `.so`.
- S3 (no regression): the sidecar, bridge protocol and the existing
  extension e2e matrix stay green throughout; every port must pass the same
  e2e scenario as its unmodified original.
- S4 (process): every WP = its own branch/PR (WPs stack in the listed
  order; `stacked-prs` skill). Story `Status` in [epics.md](../../epics.md)
  is updated in the same PR (po rule 1). Branch naming:
  `feat/wp-12<n>-<slug>`.

## Tasks

Build order top-down; each task = one WP file (Goal / Scope / Acceptance) =
one PR.

### Phase 1 — `pi-ext` framework crate (E1S2)

- T1 / [WP-1201](../../roadmap/m12-rust-extension-platform/wp-1201-workspace-pi-ext-skeleton.md) — workspace + `pi-ext` skeleton — **merged into main as `bb92239` (2026-11-21), CI 7/7 green (run 44948477220)**
- T2 / [WP-1202](../../roadmap/m12-rust-extension-platform/wp-1202-pi-ext-wire-types.md) — `pi-ext`: bridge wire types — **merged into main as `661680e` (2026-11-21), CI 7/7 green (run 44954140387)**
- T3 / [WP-1203](../../roadmap/m12-rust-extension-platform/wp-1203-pi-ext-api-core.md) — `pi-ext`: API surface — core — **merged into main as `387d713` (2026-11-21), CI 7/7 green (run 44959071977)**
- T4 / [WP-1204](../../roadmap/m12-rust-extension-platform/wp-1204-pi-ext-api-parity.md) — `pi-ext`: API surface — rest + parity — **open**
- T5 / [WP-1205](../../roadmap/m12-rust-extension-platform/wp-1205-pi-ext-user-target.md) — `pi-ext`: user target (v6 process) — **open**
- T6 / [WP-1206](../../roadmap/m12-rust-extension-platform/wp-1206-pi-ext-core-target.md) — `pi-ext`: core target (C ABI + dlopen) — **open**

### Phase 2 — core runtime (E1S3)

- T7 / [WP-1207](../../roadmap/m12-rust-extension-platform/wp-1207-n-peer-runtime.md) — N-peer runtime in the core — **open**
- T8 / [WP-1208](../../roadmap/m12-rust-extension-platform/wp-1208-discovery-v7-trust.md) — core-owned discovery + protocol v7 + trust — **open**
- T9 / [WP-1209](../../roadmap/m12-rust-extension-platform/wp-1209-port-hello.md) — port `hello` (first core extension) — **open**
- T10 / [WP-1210](../../roadmap/m12-rust-extension-platform/wp-1210-core-ext-loading.md) — core-extension loading in the core — **open**
- T11 / [WP-1211](../../roadmap/m12-rust-extension-platform/wp-1211-mixed-session-bench.md) — mixed session + bench re-check — **open**

### Phase 3 — remaining ports (E1S4)

Each: same e2e scenario as the unmodified original (same fixtures), in-core.

- T12 / [WP-1212](../../roadmap/m12-rust-extension-platform/wp-1212-port-permission-gate.md) — port `permission-gate` — **open**
- T13 / [WP-1213](../../roadmap/m12-rust-extension-platform/wp-1213-port-claude-rules.md) — port `claude-rules` — **open**
- T14 / [WP-1214](../../roadmap/m12-rust-extension-platform/wp-1214-port-prompt-customizer.md) — port `prompt-customizer` — **open**
- T15 / [WP-1215](../../roadmap/m12-rust-extension-platform/wp-1215-port-with-deps.md) — port `with-deps` (own external dependency) — **open**
- T16 / [WP-1216](../../roadmap/m12-rust-extension-platform/wp-1216-port-plan-mode-guide.md) — port `plan-mode` + porting guide — **open**

### Phase 4 — authoring framework (E1S5)

- T17 / [WP-1217](../../roadmap/m12-rust-extension-platform/wp-1217-scaffolding-docs.md) — scaffolding + authoring docs — **open**

## Log

- **L1** (2026-11-21): Epic E1 + ADRs 0001–0006 + `docs/architecture.md`
  recorded (PR #150); E1S1 done. Task list T1–T17 written.
- **L2** (2026-11-21): Tasks split into one WP file each under
  `docs/roadmap/m12-rust-extension-platform/` (WP-1201–1217, M11 convention);
  this file is now the index. Next: WP-1201.
- **L3** (2026-11-21): WP-1201 delivered — PR #151 (stack #152, stacked on
  the E1 docs PR #150) merged into main as `bb92239`, CI 7/7 green
  (run 44948477220); E1S2 at 1/6, next: WP-1202.
- **L4** (2026-11-21): WP-1202 delivered — PR #153 merged into main as
  `661680e`, CI 7/7 green (run 44954140387); E1S2 at 2/6, next: WP-1203.
- **L5** (2026-11-21): WP-1203 delivered — PR #154 merged into main as
  `387d713`, CI 7/7 green (run 44959071977; first run's only failure was
  the flaky macOS PTY test `tui_custom_pane_roundtrip`, no pi-ext
  involvement); E1S2 at 3/6, next: WP-1204. Note: GitHub stacks need ≥2
  open PRs, so the single open WP PRs are unregistered until the next
  WP PR opens (register [154, next] then).
- **L6** (2026-11-27): WP-1204 delivered — PR #190
  (`feat/wp-1204-pi-ext-api-parity`): remaining `pi-ext` API surface
  (commands/shortcuts/flags, provider registration + stream surface, MCP
  registration, `ctx.ui` surface incl. `custom` pane + no-UI default,
  `on_mcp_servers_change` + the v6 MCP wire types) and the catalog ↔ API
  parity test (52 capabilities, `pi-ext/tests/parity.rs` ↔
  `fixtures/v6-catalog.jsonl`, both directions); `pi-ext` 0.x section added
  to stability-contract.md; E1S2 at 4/6, next: WP-1205.
- **L7** (2026-11-28): PR #190 bug-review fixes (WP-1204, same branch,
  3 bugs): (1) `get_flag` now coerces by `flag.kind` per upstream
  `applyExtensionFlagValues` — a boolean flag is `true` for any CLI
  occurrence (an `=value` is ignored), a string flag takes the CLI
  string value and a bare occurrence leaves the registered default
  standing; (2) the CLI scan (`cli_flag_value`) now stops at `--`
  (everything after is positional) and is last-write-wins, matching
  upstream `parseArgs`' `unknownFlags` map — was first-match-over-entire-
  argv; (3) `pi_ext::wire::McpServerConfig` widened to the core's
  `register_server` entry shape: added `type` (`stdio`|`http`), stdio
  `cwd` and per-server `timeout` (seconds, number); `auth` stays opaque
  passthrough, now documented as a core rejection (D17) the wire still
  carries; exposure doc corrected to include `hidden`. Pinned by unit
  tests (`pi-ext/src/pi/mod.rs`: flag parse/coercion semantics) and a
  full-upstream-shaped stdio+http entry round-trip fixture
  (`pi-ext/tests/wire.rs`); the v6 catalog fixture is unchanged
  (capability set did not change).
- **L8** (2026-11-28): WP-1205 delivered — PR #191
  (`feat/wp-1205-pi-ext-user-target`, stack #192 on #190): the v6 user
  process runtime — `pi_ext::process::run` turns an `Extension` into a
  bridge-v6-speaking process (stdio NDJSON; `init` handshake with
  `protocolVersion` validation, `apiVersion` answer and the `ready`
  catalog from the stored registrations; load-time MCP forwards as v6
  `mcp_server_register` requests; per-command dispatch tasks — no
  head-of-line blocking, so a dialog or nested `executeTool` may block
  while `extension_ui_response`/`pane_key`/responses keep flowing;
  `provider_stream` ack + `provider_stream_event` lines; panic safety:
  handler code runs in a child task, a panic yields a clean error
  response / protocol default, and a single stdout writer keeps lines
  complete). Example extension `pi-ext-demo` (tools, commands, event
  handlers, flag, shortcut, provider, MCP) + NDJSON e2e harness
  `pi-ext/tests/process.rs` (15 scenarios — ready catalog, tool
  round-trip, decision block, UI dialog round-trip, provider stream,
  parse error, unknown command, panics, shutdown/EOF — no Node sidecar
  involved). Additive: `Extension::events()` (declares `ready.events`;
  Rust has no handler reflection) + a `Sync` bound (concurrent
  dispatch); `ProviderStreamFn`'s emit gains a `Send` bound (the future
  was already `Send + 'a` — the seam was unusable by a stream that
  calls `emit`); `tokio` becomes a `pi-ext` dependency. E1S2 at 5/6,
  next: WP-1206.
- **L9** (2026-11-28): PR #191 completeness-review gap fixes
  (WP-1205, same branch — 3 protocol-fidelity gaps): (1) `pane_close`
  was never emitted — `BridgePaneHost::done` now emits
  `SidecarEvent::PaneClose { id }` (the wire type already existed) when
  the pane's component calls `done(result)`, before resolving the local
  promise (protocol: `pane_close` = "the component called done(result)";
  a timed-out pane is abandoned without one). (2) `init.keybindings`
  was ignored — the handshake now parses the core's resolved keybinding
  table (action → keys) and resolves the registered shortcuts with the
  upstream `runner.getShortcuts` semantics (the 18 reserved
  editor-global ids, `runner.ts:98`: reserved built-in on the key →
  shortcut skipped + conflict diagnostic; non-reserved → shadowed,
  extension wins + diagnostic; reserved wins the merge on shared keys),
  so `ready.shortcuts`/`ready.shortcutDiagnostics` carry the effective
  set instead of the raw registrations. (3) a panicking
  `session_shutdown` handler left the process running (the core hangs
  waiting for the exit) — `on_panic` is now async and, after the
  fire-and-forget `extension_error`, exits 0 for `session_shutdown`.
  Demo gains a `pane` tool (custom-pane round-trip) and a
  `session_shutdown` handler (panics on `reason: "panic"`); harness
  gains 3 e2e scenarios (18 total): pane round-trip asserting the
  `pane_close` line, keybinding-table resolution (absent table →
  default; reserved on the key → blocked + diagnostic; reserved
  overridden away → advertised again; non-reserved → shadowed +
  diagnostic), panicking shutdown handler → `extension_error` then
  exit 0.
- **L10** (2026-11-28): PR #191 bug-review fixes 1–9
  (WP-1205, same branch — the bug review found 9 runtime bugs; all
  fixed inside `pi-ext/src/process.rs` + demo/harness, no redesign):
  (1) the EOF/stdin-error exit was a raw `process::exit`, dropping
  queued stdout lines (and able to die mid-line) — the dispatch loop
  and the pre-init handshake now use the async shutdown path: the
  single writer drains its queue, flushes, then exits. (2) a
  timed-out custom pane never emitted `pane_close` (the TUI pane
  stayed open and swallowed all keys) — the timeout now closes an
  opened pane before resolving to the upstream default (sidecar
  `finish()` → `close()`; supersedes L9's "abandoned without one").
  (3) a panicking pane factory was the one handler kind the panic
  capture missed (full capability-timeout hang, no `extension_error`,
  wrong log) — `custom()` now `select!`s on done_rx / the factory
  task / the timeout: a `JoinError` emits `extension_error` (+
  `pane_close` if the pane had already opened) and resolves to the
  default immediately; `PaneOpen` moved to the component's first
  host call (sidecar order — a failed factory emits no
  `pane_open`); the close is idempotent across the done/timeout/
  panic/ended paths. (4) no line-length cap (unbounded memory on a
  huge single line) — both read loops now enforce the sidecar's
  `MAX_LINE` = 1 MB with its typed parse errors (`line too long
  (…)`, `line too long (unterminated, …)` + buffer reset). (5) lines
  sent in the same pipe chunk as `init` (after it) were silently
  lost — the handshake and the dispatch loop now share ONE stdin
  reader (sidecar pump), so the remainder of the chunk is processed.
  (6) `send_dialog` leaked its `dialogs` entry on timeout — removed
  after the wait, like `request()`. (7) shortcut dispatch was
  case-sensitive on the stored key and duplicates were never deduped
  — dispatch compares lowercased keys and `resolve_shortcuts` dedupes
  on the lowercased key (last wins + "registered by both" diagnostic,
  upstream Map semantics; `ready.shortcuts` keeps the registered
  case). (8) the load-time MCP forward went out AFTER `ready` while
  the comment claimed before — the forward lines now emit
  synchronously before the init response + ready (sidecar order);
  only the response wait + typed failure stay in a task. (9)
  `custom()` waited for the factory task to complete after
  `done(result)` — `done` is now the pane's end signal: a lingering
  task is aborted, not awaited.
  Observable wire-order changes: (a) the load-time
  `mcp_server_register` forward now precedes the init response +
  ready (was after); (b) `pane_open` now goes out on the
  component's first host call instead of before the factory runs —
  identical happy-path order (`pane_open` before the first
  `pane_update`), but no `pane_open` for a factory that fails before
  its first host call. Protocol doc updated accordingly (Handshake
  step 4, Custom pane timeout contract).
  Demo: the `pane` tool gains a `mode` input (`panic` / `panic_late`
  / `timeout` / `hang`) and the shortcut registers as `Ctrl+D`
  (mixed case, to pin the case-insensitive dispatch). Harness:
  9 new e2e scenarios (18 → 27) — `eof_flushes_queued_lines` +
  `eof_before_init_flushes_and_exits_one`,
  `same_chunk_as_init_lines_are_processed`,
  `line_cap_rejects_huge_lines`, `pane_timeout_closes_pane`,
  `pane_factory_panic_extension_error` +
  `pane_factory_panic_late_closes_pane`,
  `pane_done_then_lingering_task_resolves`,
  `shortcut_dispatch_case_insensitive` — plus 2 unit tests
  (`resolve_shortcuts_dedupes_lowercased_keys`,
  `dialog_timeout_releases_its_entry`); `init_kb` now pins the
  MCP-forward-before-init-response wire order.
- **L11** (2026-11-28): WP-1206 delivered — PR #193
  (`feat/wp-1206-pi-ext-core-target`, stack #192 on #191): the
  cdylib target for core extensions (ADR 0006) — `pi_ext::core` with
  the `pi_ext_core_init_v1` entry, `PI_EXT_CORE_API_VERSION = 1`
  (mismatch → clean init failure, never a crash), the fixed C
  `PiCoreApi` vtable mirroring the bridge command surface +
  `PiCoreExtCallbacks` (installed by the extension), JSON payloads
  across the boundary (the WP-1202 wire types), extension state
  behind the opaque `user_data` pointer (one process-wide state per
  cdylib — `user_data` is the state pointer itself, echoed by the host
  and identity-checked on every callback; a second init fails until
  `shutdown` releases the state), a private multi-thread tokio runtime
  for blocking handler work. The shared dispatch core
  (`pi_ext::dispatch` — events/commands/shortcuts/tools, provider
  lookup) is now bound to **both** transports (stdio v6 and vtable —
  one set of dispatch semantics, no drift); small additive changes:
  `ProviderStreamFn` is `Arc<dyn …>`, `ExtensionTransport` gains a
  `cli_flag` hook (the core transport answers flags from the vtable
  `get_flag`, the process transport from argv), `PaneDescriptor`
  serializes (the `pane_update` payload). **Fault boundary (ADR
  0006), both sides:** the trampolines are plain `C`-ABI and catch
  `catch_unwind` *inside the cdylib* — a panic unwinding across the
  DSO boundary is a *foreign exception* the host's Rust runtime
  cannot catch (it would abort), so the extension side is the
  reliable half: a caught panic marks the extension faulted (state
  flag + `extension_error` log), the call returns the
  `extension faulted` error (`pi_ext::core::FAULT_MARKER`), and a
  faulted extension refuses every further call; the host mirrors it
  with its own `catch_unwind` backstop + the marker (skipped for the
  rest of the session); panicking provider stream producers surface
  as a typed terminal `Error` event (provider-plugin pattern).
  Example cdylib `pi-ext-core-example` (tools, commands, decision
  event, dialogs, flag, shortcut, provider, MCP forward, panicking
  command) + the `dlopen` test host (the ADR 0006 CI gate): ready
  catalog, init-time vtable calls, tool/command round-trips,
  decision + F&F events, provider streams, the fault boundary, host
  skip, shutdown + re-init, version mismatch. Contract doc
  `docs/core-extension-abi.md` (structs, payload shapes, ownership,
  error/fault conventions, lifecycle) + `docs/architecture.md`
  fault-boundary section corrected + test matrix
  (`docs/tests/pi-ext-core-host.md`). E1S2 at 6/6 — the `pi-ext`
  crate now supports **both** extension targets; E1S2 done, next:
  WP-1207 (Phase 2 — the N-peer runtime in the core).
- **L12** (2026-11-28): PR #193 completeness-review gap fixes
  (WP-1206, same branch — the completeness review: code delivered and
  green, but `docs/core-extension-abi.md` misdescribed the shipped C
  ABI in layout-critical ways; docs + test matrix only, no code
  semantics touched): (1) inverted init return convention — the doc
  said "returns 1 on success, 0 on failure" (and "mismatch → return
  0"); the shipped `pi_ext_core_init_v1` returns **0 on success**,
  non-zero on failure (NULL api / version mismatch / already
  initialized / panicking init — all logged, none fatal; pinned by the
  init-lifecycle test). (2)+(3) the documented `PiCoreApi` /
  `PiCoreExtCallbacks` ≠ the shipped `#[repr(C)]` structs — the doc
  showed a `void* user_data` member neither struct has (shipped:
  `user_data` is extension-owned — the extension passes its state
  pointer to `install_callbacks`, the host echoes it back as the first
  argument of every callback and never allocates/frees/mutates it;
  `PiCoreApi` carries `initial_ctx` instead — the host's JSON context
  seed) — both listings regenerated verbatim from
  `pi-ext/src/core.rs` (field names, types, order: 22 vtable fields
  incl. `register_provider` / `register_mcp_server` / `set_session_name`
  / `set_model` / `set_thinking_level` / `exec`, no `pane_open` — panes
  open lazily on the first `pane_update`; all 9 callbacks take
  `user_data` first). (4) `execute_tool` — the doc said
  `{id?, tool, input}` → NULL (result via `on_event` `tool_result`);
  shipped: `{ toolCallId, toolName, input }` → `AgentToolResult` JSON
  or `{"error":…}` (the result flows through the return value; the
  `tool_result` decision event is a separate subscription). (5)
  lifecycle — `shutdown` only tears down state (idempotent; drops the
  runtime; the `user_data` pointer dies); the `session_shutdown`
  handlers run only when the host sends a `session_shutdown` event via
  `on_event` (subscribed, fire-and-forget) — documented as its own
  step *before* `shutdown`. (6) the `on_event` decision example showed
  the handler-result shape (`{"block":true,…}`); the shipped
  `tool_call` decision payload is `{"result":…,"input":…}` (`input`
  echoed unchanged). The same wrong strings elsewhere: test matrix
  T-01/T-02/T-10 (inverted init return), T-06 (stale `result_json`
  term), T-09 ("fresh `user_data`" → re-init on the same library after
  shutdown) + the L11 sentence ("a process-global `user_data →
  CoreState` map — no singletons, re-init on a fresh `user_data` is
  independent" → one process-wide state per cdylib, identity-checked
  pointer; "single-thread tokio runtime" → multi-thread). Drift guard
  added: `pi-ext/tests/abi_doc.rs` parses the two `#[repr(C)]` field
  lists (names, order) out of `core.rs` and out of the doc's C
  listings and asserts they match (lightweight variant of the WP-1204
  parity-test pattern); the doc blocks are marked "generated from
  core.rs — keep in sync"; the dlopen host test remains the live
  layout check (both structs built by value, real `.so`). Round-2
  re-review: one remaining stale term — `docs/architecture.md`
  (C-ABI section) said decision handlers return `result_json`; the
  shipped decision payload field is `result` → fixed (the only other
  occurrence of `result_json` is this entry's historical T-06
  quotation).
- **L13** (2026-11-28): PR #193 bug-review fixes 1–8
  (WP-1206, same branch — the bug review found 8 bugs; 3 substantive
  pane/lifecycle, 2 robustness, 3 doc/contract; no vtable redesign —
  the v1 layout is frozen):
  (1) **med** the core-target `custom()` pane had no timeout — a hung
  component wedged the host thread forever (the host thread blocked in
  the trampoline cannot time the pane out; the stdio target enforces
  the capability timeout). Fixed: `CoreUi::custom` now `select!`s on
  done_rx / the factory task / the capability timeout (resolve to the
  upstream default + `close_pane_once` on timeout, same as the stdio
  target's fixed behavior). The core target has no init handshake, so
  the timeout is a v1 default (`DEFAULT_PANE_TIMEOUT_MS` = 30 s),
  overridable in the `initial_ctx` seed's `paneTimeoutMs` (the stdio
  negotiated-`timeoutMs` counterpart). The wrong "the host enforces
  it" comment is corrected. Pinned by the dlopen host T-12 (a `hang`
  pane at seed `paneTimeoutMs=400` → `null` + close).
  (2) **med** transport divergence: `next_key` before `update` opened
  the pane on the process target but reported "pane gone" on the core
  target (the WP-1205 `pane_open`-on-first-host-call design landed in
  stdio, not the vtable path). Fixed: the shared dispatch core
  (`pi-ext/src/dispatch.rs`) is now the **single source of the
  pane-open semantics** — a `dispatch::PaneState` (waiters / done /
  opened / closed / result / `blocked`) with the lazy `open()` (the
  first host call — `update` *or* `next_key` — opens the pane),
  `close_once()` (idempotent, only-if-opened) and `result()`; both
  transports use it. Core's fresh open is signaled with the first
  `pane_update` (an empty descriptor carrying the negotiated
  `blocked` — the core vtable has no `pane_open` slot; the host opens
  lazily on the first update), so `next_key`-first now opens the pane
  on both transports. Pinned by the dlopen host T-11 (the example
  pane's first host call is `next_key` before any `update`; the host
  sees the open, pumps the key from another thread, `done` →
  `pane_close`). The 27-scenario stdio harness stays green (the
  regression net for the shared dispatch).
  (3) **low** a panicking `init` leaked the whole extension state
  incl. its tokio runtime (4 worker threads) — the `Box` was
  `into_raw`'d before `ext.init` ran and never freed on the unwind.
  Fixed: an `InitTakedown` RAII guard tears down the partially-created
  state (drops the runtime — `Runtime::drop` blocks until the workers
  exit) on any unwind before install; the success path `complete()`s
  it. Pinned by `init_lifecycle_is_clean` (the thread count is
  compared min-over-window against the baseline, Linux; verified to
  FAIL when the teardown is disabled).
  (4) **low** the doc's "append-only ABI" claim contradicted the
  strict version check. Fixed: `docs/core-extension-abi.md` states the
  actual policy — strict check, **no append-only compatibility
  promise**; any struct change (even a field added at the end)
  requires a version bump (`PI_EXT_CORE_API_VERSION` + the entry
  suffix together); a v1 extension refuses a mismatched host, and a
  host supporting several versions probes the entry symbols by version
  suffix.
  (5) **low** the cdylib installed a process-global panic hook and
  `LAST_PANIC` could carry a non-extension panic message (the cdylib
  shares the host's process). Fixed: no process-global hook on the
  core target — the trampoline's `catch_unwind` carries the payload
  (`panic_message(&payload)`), so a non-extension panic is never
  misattributed. A panicking *pane factory task* surfaces with a
  generic message (a tokio `JoinError` carries no payload — the task
  boundary swallows it); documented as the one exception. The stdio
  target keeps its hook (the extension *is* its own process — safe).
  (6) **low** the doc claimed the example cdylib includes a "custom
  pane" — it didn't, so the core pane path was uncovered by CI.
  Fixed: the example gains a `pane` command (first host call
  `next_key` before any `update`, then `update`, then `done` with the
  pumped key; a `hang` mode) and the dlopen host drives it (T-11 +
  T-12 — which also pins #2 and #1). The doc claim is now true.
  (7) **low** `set_active_tools` was a dead vtable slot (no call site
  anywhere in `pi-ext`; the framework has no `setActiveTools` mirror).
  Chose the smaller correct option: the slot is **kept** (ABI
  stability — the v1 layout is frozen) and explicitly marked **reserved
  in v1** in the ABI doc (the host derives the active set from the
  registered tools' `defaultActive`; the v1 host may implement it as a
  no-op). Not removed.
  (8) **low** the `ProviderStreamFn` `Box`→`Arc` breaking change (the
  core target shares the fn with a spawned stream task) had no
  recorded migration note. Fixed: recorded in
  `docs/stability-contract.md`'s pi-ext 0.x section (the
  0.x minor-breaks policy is the record) — closure callers are
  unaffected (the boxing is internal); explicit `ProviderConfig` /
  `ProviderStreamFn` constructors wrap in `Arc::new(…)` instead of
  `Box::new(…)`, and the fn is now `Clone`.
  Docs: `docs/core-extension-abi.md` (strict version policy, the
  `Custom panes (v6)` section — lazy open on the first host call,
  end/close, the extension-enforced capability timeout — the
  panic-attribution note, the `initial_ctx` `paneTimeoutMs` seed field,
  the `set_active_tools` reserved note, the example/host list now true),
  `docs/stability-contract.md` (the `ProviderStreamFn` note), the test
  matrix T-02/T-08 + T-11/T-12. Example cdylib + dlopen host updated
  (the pane command, the seed `paneTimeoutMs`, the host's pane pump
  from a separate thread — the ABI threading contract). `cargo fmt`
  clean, clippy no new warnings, full workspace `cargo test` green
  (24 lib + 27 stdio-harness + dlopen host).


- **L14** (2026-11-29): WP-1207 delivered — PR #194
  (`feat/wp-1207-n-peer-runtime`, stack #192 on #193): the N-peer
  bridge runtime in the core (`src/bridge.rs`, ADR 0001) — the 1:1
  `BridgeClient` generalized to N bridge peers: the sidecar becomes
  peer #0 with byte-identical behavior (handshake, decision flow,
  timeouts, exit-code semantics), Rust extension subprocesses (bridge
  v6 over stdio) join as further peers through the same transport seam
  (additive `transport::spawn_cmd`). One `BridgeClient` state machine
  per peer (`Running`/`Degraded`/`Stopped`, no respawn) with its
  `ready` registry (tools/active set/commands/shortcuts/flags/
  providers/events); per-peer event pumps feed ONE tagged event stream
  to the (unchanged-otherwise) event task, and the agent loop talks to
  the runtime (`ctx.rt`), not to N clients. F&F fan-out to the
  subscribed peers; decisions combined in architecture order (in-core
  slot → sidecar → user peers path-sorted): first `block` wins
  (short-circuit), `tool_call` input threads through the peers, context
  messages thread, `input` transforms chain (`handled` short-circuits),
  `before_agent_start` messages concatenate + `systemPrompt` threads,
  `tool_result` merges field-level, `user_bash`/`session_before_compact`
  first non-null wins — and ONE successful answer passes through
  verbatim (the 1:1 behavior, byte for byte). Model tool set merged
  across peers (active tools, architecture order); a name collision
  drops the later peer's tool + logs a diagnostic once. A Degraded
  peer's tools are dropped and its decisions resolve to protocol
  defaults; the other peers continue. Req/resp routing
  (`command`/`shortcut`/`extension_tool_call`/`provider_stream`) to the
  owning peer (no owner = the sidecar's exact typed error); dialogs +
  custom panes route back to their origin peer (the TUI does not know
  which peer asked). Shutdown: `session_shutdown` to every running
  peer — the sidecar's exit-code semantics unchanged (degraded → 3,
  non-zero shutdown exit / hang → 2), a user peer's exit never touches
  the run's outcome (crash isolation), a hung user peer is killed after
  5 s (new `BridgeClient::child_kill`, `try_wait`-polling reaper). The
  cli wires the sidecar only today — discovery + protocol v7 stay
  WP-1208. Acceptance: `src/bridge.rs` tests + fixture
  `tests/fixtures/fake-v6-peer.mjs` (a fake v6 peer — the
  Rust-extension-subprocess protocol shape, no discovery): sidecar +
  two fake v6 peers in one session, kill one mid-session → only its
  tools drop (typed `Unknown extension tool` error), the surviving peer
  + sidecar continue, clean shutdown; first-`block`-wins +
  tool-collision drop. Full existing suite green (the sidecar e2e
  harness runs through the runtime unchanged), `cargo fmt` clean,
  clippy `--all-targets` no warnings. Docs: README architecture,
  `docs/architecture.md` (bridge + user-extension runtime notes),
  test matrix `docs/tests/bridge.md`. E1S3 next: WP-1208
  (core-owned discovery + protocol v7 + trust). CI 7/7 green
  (run 46210393785).
- **L15** (2026-11-29): PR #194 completeness-review gap fixes 1–2
  (same branch — the completeness review verdict was INCOMPLETE with two
  minor gaps; both fixed, no scope added):
  1. **Sidecar exit-code edge (minor):** a sidecar (peer #0) exiting
     non-zero BEFORE reaching `Running` (dies mid-handshake) — the old
     1:1 cli (pre-WP-1207, verified against
     `origin/feat/wp-1206-pi-ext-core-target:src/cli.rs`) waited for and
     checked the sidecar exit code ONLY when `state == Running`; a
     pre-Running death never had its exit code read: the run continues
     with built-ins, `degraded_seen` stays false (degrade fires only
     Running→Degraded), the process exits 0 (the one specific error of
     that path — a non-built-in provider with the sidecar unavailable —
     bails at startup and is unchanged). `BridgeRuntime::shutdown`
     instead waited for the sidecar exit unconditionally and recorded the
     non-zero code in `fail` → exit 2/1. Fix in `src/bridge.rs`: the
     sidecar branch now skips the wait + code check entirely unless the
     state was `Running` (the old cli's exact gate — byte-identical
     arms, including the `unreachable!` and the 10 s hang message); and
     `note_state_change` no longer logs the misleading "bridge peer
     DEGRADED" line for a peer that never reached `Running` (Stopped =
     "bridge stopped", as before the refactor; the one-shot slot is
     released so a later real Running→Degraded transition still logs).
     Pinned by `sidecar_dies_mid_handshake_exit_code_unchanged`
     (fixture `fake-v6-peer.mjs` gains `--die-after-init <code>`:
     answers `init`, flushes, exits `<code>` before `ready` — exit 7 in
     the test; asserts `Stopped` not `Degraded`, no `degraded_seen`,
     `shutdown` records no failure).
  2. **Flags aggregation (trivial):** scope bullet 3 names flags among
     the six aggregated categories, but the runtime only had per-peer
     storage (`flags: Mutex<Vec<Value>>`, dead code — never read). Fix in
     `src/bridge.rs`: a `BridgeRuntime::flags()` aggregator in the same
     shape as the other categories — architecture order (sidecar → user
     peers, per-peer wire order); a flag-name collision: the EARLIER
     source wins, the later one is dropped + logged once (the
     tool-collision rule's direction, sharing the collision-once set);
     like `ext_models` it is the peer set's registered state (no
     liveness filter). The `flags` field's `dead_code` allow is gone.
     Consumer check: the core has NO flag consumer yet (no `--flag` CLI
     option, no `get_flag`, no TUI/RPC surface) — the sidecar registers
     flags on the wire today (`ready.flags`), but nothing in the Rust
     core reads them; `flags()` is therefore test-driven (the same
     `cfg_attr(not(test), allow(dead_code))` convention as
     `peer_client`/`take_peer_ready_rx`) and noted in the PR body; the
     surface lands with WP-1208+. Fixture `fake-v6-peer.mjs` gains
     `--flag <name:type:default>` (repeatable; boolean/number defaults
     coerced, `extensionPath` = the peer name). Pinned by
     `flags_aggregated_architecture_order_collision_earlier_wins`
     (dead sidecar slot + two flag-only peers; asserts the order, the
     earlier-source-wins collision direction, and type survival).
  Docs: test matrix `docs/tests/bridge.md` (T-07/T-08 + fixture options).
  Full workspace `cargo test` green (539 tests; the sidecar e2e harness
  is the regression net), `cargo fmt` clean, clippy `--all-targets` no
  warnings (the `flags` dead_code is gone). CI 7/7 green
  (run 46217950678; the only first-attempt failure was the known-flaky PTY
  test `tui_custom_pane_roundtrip` on ubuntu — the same unresponsive-screen
  signature as the earlier main runs with unrelated diffs, passed on
  re-run).
- **L16** (2026-11-29): PR #194 bug-review fixes 1–5 (same branch — the
  bug review found 5 bugs; all fixed, no scope added):
  1. **HIGH — `input` decision combination lost the earlier peer's
     transform / `handled` whenever a later peer answered null (or a no-op)**
     (`src/bridge.rs`, `decision_input`): the combine closure took
     `datas.last()` — a later peer's `data: null` (the v6 fast path for a
     no-handler peer) or explicit `continue` (a no-op) OVERWROTE the
     accumulated result, so the run silently used the original input
     instead of the earlier peer's transform. Fixed to the upstream
     `emitInput` rule (`runner.ts:1532`, the single-reference): transforms
     chain (each peer sees the previous peer's final text, unchanged),
     first `handled` short-circuits (later peers not asked), and a
     null/no-op answer contributes NOTHING — the combined result (≥2
     successful answers) is built the way upstream builds its single
     result: `handled` → that data; a transform applied →
     `{ action: "transform", text: <final threaded text> }`; else
     `{ action: "continue" }`. The n=1 reduction holds by construction:
     ONE successful answer still passes through verbatim in `combine`'s
     1-answer branch (byte-for-byte 1:1 behavior — the 59-test sidecar
     e2e harness is the regression net and stayed green). Also tightened
     the threading to the upstream rule: only `action: "transform"`
     updates the chained text (a `continue` carrying a stray `text` no
     longer counts). Pinned by
     `input_transform_survives_later_null_and_noop` (alpha `--transform-input
     :A` → null `--no-handlers` → noop `continue`; the run must use
     `hello:A`) + `input_handled_survives_later_null` (null → handled; the
     marker survives the ≥2-answers combine).
  2. **LOW — sidecar shutdown arm mis-handled signal death**
     (`src/bridge.rs` `shutdown` + `src/client.rs`): the exit channel was
     `watch<Option<i32>>`, so a signal death (`status.code() == None`) was
     indistinguishable from "still running" — `wait_exited` consumed the
     one `send_replace(None)` notification and then hung, so the sidecar
     arm burned the full 10 s and recorded a misleading
     `sidecar did not exit after session_shutdown` failure (exit 2) instead
     of the crashed-sidecar semantics (exit 3); the `Ok(None) =>
     unreachable!` arm was the same ambiguity as a latent panic. Fixed at
     the root: the exit channel is now `watch<Option<Option<i32>>>`
     (`None` = not exited / no child; `Some(Some(c))` = exit code `c`;
     `Some(None)` = exited without a code — killed by a signal),
     `wait_exited()` returns the triple, and the sidecar arm handles
     `Ok(Some(None))` with the old 1:1 cli's exit-code rule for a sidecar
     that dies without a clean exit: log + `BridgeClient::note_signal_exit`
     (sets `degraded_seen` → run exits 3), NO shutdown failure. The user-
     peer arm logs a signal death the same way a non-zero exit is logged
     (crash isolation: the run's outcome is untouched). Pinned by
     `sidecar_sigkill_mid_session_shutdown_no_panic` (kill the sidecar
     mid-session, shut down immediately — no panic, no 10 s hang, the
     death is recorded; platform-portable: a unix kill is a signal death →
     degraded (exit 3), no failure; a windows kill is a non-zero exit →
     the pre-existing non-zero-shutdown-exit rule records the failure).
     `--die-after-init` test updated to the new signature
     (`Some(Some(7))`).
  3. **LOW — late `ready` activated a peer mid-run without `session_start`**
     (`src/bridge.rs` `on_ready` + `src/cli.rs`): a peer whose `ready`
     arrived after the session started was activated having missed the
     startup `session_start` fan-out — its handlers ran half-initialized
     (no session context). Fixed: `BridgeRuntime` tracks
     `session_started` (the cli marks it at the startup fan-out point,
     sidecar available or not) and `on_ready` sends a late peer the SAME
     `session_start` line an early peer got (`reason: "startup"`) when it
     subscribed — the minimal catch-up (a v6 peer records its session
     context from `session_start`; the dispatch skips it for
     unsubscribed peers). Documented in `docs/bridge-protocol.md`
     (Handshake §7). Pinned by `late_ready_gets_session_start_catchup`
     (fixture `--ready-delay 800 --session-start-prefix late:` — its input
     handler transforms ONLY after seeing `session_start`; the
     mid-session `input` decision returns the `late:` transform).
  4. **LOW (diagnostic) — the per-peer DEGRADED line could be missed**
     (`src/bridge.rs`, `note_state_change` + new observation points): the
     gate keyed on the CURRENT state — a peer that degraded and then got
     `Stopped` (shutdown) before any observer ran logged NOTHING (the
     double transition swallowed the one-shot slot), and transitions
     caused by a request timeout / write failure / mid-run child exit were
     only observed if an UNRELATED call site (fan-out, tool-set read,
     decision) ran later. Fixed total: the gate keys on the transition
     FACT (`degraded_seen` — set exactly once on Running→Degraded), and
     every path that can cause a degrade now observes it — `peer_decision`
     post-request (timeout / write failure), `fan_out` post-fire,
     `request` post-request, and a per-peer sweep in `shutdown` (a
     mid-run death observed only at run end still logs). The one-shot CAS
     keeps it EXACTLY one line per peer; a peer that never reached
     `Running` still logs nothing. Pinned by
     `degraded_line_total_exactly_once_per_peer` (`corelog` routed to a
     file via a new `corelog::reset()`; alpha exit-path → exactly one line,
     no re-log on a second observation; beta exit-path + `Stopped` before
     observation → still exactly one line; dead sidecar slot → zero). The
     hang (request-timeout) path degrades through the same gate — forcing
     it needs the 30 s `INIT_TIMEOUT_MS`, which the suite does not pay.
  5. **MED (test gap, masked #1) — `fake-v6-peer.mjs` could not simulate a
     no-handler peer**: the fixture always answered decisions, so the
     combination bug was invisible. Extended (faithful to the real v6
     transport, `pi-ext/src/process.rs`/`dispatch.rs`): `--no-handlers`
     (ready `events: []` + every decision answered `success` +
     `data: null` — the exact v6 fast-path shape), plus the test-support
     flags `--transform-input <suffix>`, `--handled-input`,
     `--session-start-prefix <p>`, `--ready-delay <ms>` (bugs 1 and 3).
     Fixture `respond` now always carries the `data` field on success
     (explicit null) — the real `response_line` shape (previously the
     fixture omitted it for nulls; the core normalized both, so no
     behavior change).
  Docs: `docs/bridge-protocol.md` (Handshake §7 late-handshake catch-up;
  `input` decision semantics: the N-peer combine rule), test matrix
  `docs/tests/bridge.md` (T-09–T-13 + fixture options).
  Full workspace `cargo test` green (544 tests = 539 + 5 new; the sidecar
  e2e harness is the regression net for the n=1 reduction), `cargo fmt`
  clean, clippy `--all-targets` no warnings. CI 7/7 green
  (run 46230325976; the first run's only failure was the bug-fix-2 test
  on windows — a kill is a signal death on unix but a non-zero exit on
  windows (std `TerminateProcess(handle, 1)`), so the test was made
  platform-portable: cross-platform pins = no panic, no 10 s hang, death
  recorded (degraded OR failure, never a clean exit, never the hang
  message) + the exact unix degraded rule under `#[cfg(unix)]`).
- **L17** (2026-11-29): WP-1208 delivered — PR #195
  (`feat/wp-1208-ext-discovery`, stack #192 on #194): core-owned
  extension discovery + bridge v7 + the WP-1102 trust gate for Rust user
  extensions (ADR 0004). The core (new `src/discovery.rs`) scans
  `<cwd>/.pi/extensions` (project) → `<agentDir>/extensions` (agent) → each
  `--extension-dir` (CLI), alphabetical within each dir, deduped by absolute
  path per kind, and classifies each candidate: a directory with a
  `pi-ext.toml` manifest → a Rust peer (spawned over the same bridge
  transport, joining `BridgeRuntime` as peers #1..N after the sidecar #0,
  given the same v7 `init` + a bounded `ready` wait before the session
  starts); other TS shapes → the explicit list. Bridge v7 is an additive
  delta over v6: `init` gains `extensions: [{path, kind:"ts"}]` +
  `protocolVersion: 7`; the sidecar loads EXACTLY the v7 list (own
  discovery disabled) and a v6 init (no field) keeps its own discovery
  (backward-compat fallback kept for robustness — documented). The `pi-ext`
  process transport now accepts `protocolVersion` 6 or 7 and ignores the
  sidecar-only `extensions` field. `pi-ext.toml` manifest (hand-rolled TOML
  subset, no new dependency): `name`, optional `description`, `bin` as a
  string or a `[bin]` table keyed by target triple (host triple from a new
  `PI_RUST_TARGET_TRIPLE` build env). The core does not build extensions.
  Trust (WP-1102 resolution reused, no fork): a project-scope Rust extension
  is inert unless the project is trusted (never spawned — zero effect);
  agent/CLI scope are not gated. A missing/invalid manifest, a missing
  `bin` for the host triple, or a non-executable `bin` is a logged
  diagnostic + skip (never a crash, never blocks the other extensions). The
  startup `session_start`/`mcp_servers_change` fan-out gate is generalized
  from "sidecar subscribed" to "any peer subscribed" (a Rust-only
  subscriber now receives the startup events). Acceptance: 17 discovery
  unit tests + the pi-ext v7 handshake test + three e2e —
  `rust_project_extension_trust_gate` (untrusted → trust-gate diagnostic +
  `hello` absent; `--approve` → spawns + `hello` returns "Hello, world!"),
  `rust_extension_missing_bin_clean_error_others_load` (bad Rust ext
  skipped, the v7-loaded TS ext still works), `rust_extension_nonexecutable_
  bin_clean_error` (unix). Full workspace suite green (564 passed),
  `cargo fmt` clean, clippy `--all-targets` no warnings. Two portability
  fixes were required to make the e2e build on all CI OSes: (1) a pre-existing
  latent `c_char` bug in `pi-ext/src/core.rs` — the `PiCoreApi` vtable
  declares string params `*const u8` but the call sites passed
  `CString::as_ptr()` (`*const c_char` = `*const i8` on x86_64), so pi-ext's
  lib / the `pi-ext-demo` bin compiled on aarch64 but failed on x86_64 with
  20×E0308 (latent: CI never built the rlib); fixed by `to_cstr` returning a
  `CStr8` wrapper whose `as_ptr()` yields `*const u8` (behavior-preserving
  byte-pointer cast, no ABI change); (2) on Windows cargo names the bin
  `pi-ext-demo.exe`, so `pi_ext_demo_bin()` appends `.exe` under
  `#[cfg(windows)]` (the manifest `bin` + spawn now agree). Docs:
  `docs/bridge-protocol.md` (v7 section + `init` row + handshake),
  `docs/architecture.md` (core-owned discovery + trust). E1S3 next: WP-1209
  (or the next E1S story). CI 7/7 green (run 46242242533).
- **L18** (2026-11-29): PR #195 completeness-review gap fixes 1–3
  (same branch — the completeness review verdict was INCOMPLETE with
  three code/doc mismatches, all in `docs/bridge-protocol.md`; all
  fixed on the doc side — no code change, no scope added):
  1. **Classification line ≠ code (L283):** the doc claimed a TS
     extension is a `.ts`/`.mts`/`.cts` file, or a directory with an
     entry point (`index.ts`/`index.js`/`main.ts`/`main.js`/
     `package.json` `main`). `src/discovery.rs` actually classifies:
     a file whose name ends in `.ts` or `.js` (`.mts`/`.cts` do NOT
     end in `.ts` → ignored); a subdir carrying `pi-ext.toml` → Rust
     peer (the manifest wins even over an `index.ts`); a manifest-free
     subdir → its `package.json` `pi.extensions` (non-empty string
     array, existing paths, declared order) else `index.ts` else
     `index.js`; anything else (other files, entry-point-less subdirs)
     is ignored. Doc rewritten to the code's exact rules, incl. the
     ignored cases, the broken-symlink skip, and the `--extension-dir`
     file/own-entry-point/container distinction.
  2. **Manifest example failed to parse (L291):** the example had a
     trailing comment after a value (`name = "my-ext"  # required…`)
     AND both `bin = "…"` and the `[bin]` table — the shipped TOML
     subset parser rejects both (whole-line `#` comments only; `bin`
     as string AND table is a clean error). Rewritten as two
     separate parseable examples (single `bin`; `[bin]` table); the
     intro line now documents the comment subset. Verified by pasting
     both blocks through `parse_manifest` in a throwaway unit test
     (pass; the old forms still fail) — test removed, the diff stays
     docs-only.
  3. **v7-omission semantics ≠ sidecar code (L274):** the doc said a
     v7 init omitting `extensions` loads "no user TS extensions
     (explicitly none)". `sidecar/bridge.mjs` switches on field
     PRESENCE, not version: `Array.isArray(command.extensions)` → load
     exactly that list (even `[]` → no user TS extensions — the
     "explicitly none" form); field absent (v6, or a v7 init missing
     it) → own-discovery fallback. The core (`src/cli.rs`) always
     sends the field (empty array when nothing was discovered), so
     the omitted-field corner is unreachable from the core. CHANGED
     THE DOC, not the code: the fallback is the deliberate, cheaper
     graceful-degradation path (a buggy v7 sender degrades to
     pre-WP-1208 behavior instead of silently losing every TS
     extension), and the strict "none" case is the empty list. The
     final rule is documented precisely.
  Consistency pass over the v7 section + `src/discovery.rs` doc
  comments: the module doc already matches the code; no stale
  classification/manifest/v7-omission claims in `docs/architecture.md`
  or ADR 0004. Two precision nits folded into the same section: dedup
  is by lexical absolute path; a `--extension-dir` that is a file is
  one TS entry whatever its extension. Docs-only diff: `cargo fmt`
  clean, no behavior change. CI 7/7 green (run 46247152275).
- **L19** (2026-11-29): PR #195 bug-review fixes 1–4 (same branch — the
  bug review found 4 LOW bugs in the WP-1208 manifest parser + one docs
  nit; all fixed, no scope added):
  1. **Raw control chars accepted in `pi-ext.toml` basic strings**
     (`src/discovery.rs`, `parse_basic_string`): the char loop pushed
     any non-backslash byte, so a raw NUL (or any control char) inside a
     string silently parsed — TOML forbids unescaped control chars in
     basic strings. Now a clean error `raw control char '\u{0}' in
     string` for `< 0x20` except tab and for `0x7f`; a raw tab stays
     accepted (legal TOML) and the `\t` escape is untouched.
  2. **BOM-prefixed manifest → misleading `unknown key` error**
     (`src/discovery.rs`, `parse_manifest`): the invisible BOM made a
     perfectly normal manifest read as a false "unknown key" for
     `name`. Now a leading UTF-8 BOM is stripped before parsing (a BOM
     is not valid TOML content anyway — same strip as
     `read_pi_extensions` does for `package.json`).
  3. **Empty `[bin]` table mis-reported as missing key**
     (`src/discovery.rs`, `parse_manifest`): `name = "a"\n[bin]` said
     `missing required key 'bin'` — the `[bin]` header alone never
     populated the table, so the "table is empty" arm was dead code.
     The parser now tracks that the `[bin]` section was seen and an
     entry-less `[bin]` errors `` `bin` table is empty (expected at
     least one target-triple key) `` — pointing at the actual problem.
  4. **Docs undercounted a `--extension-dir`'s entries**
     (`docs/bridge-protocol.md`, L286): "is that one TS extension"
     implied a single entry, but the code adds ALL existing
     `pi.extensions` paths (or the entry point). Rephrased to "is a TS
     extension entry (all existing `pi.extensions` paths, or the entry
     point)".
  Tests: `manifest_string_raw_control_chars` (NUL + other control
  chars → clean error; raw tab and the `\u0000` escape → accepted),
  `manifest_bom_prefixed_parses`,
  `manifest_empty_bin_table_names_the_section`. 20 discovery unit tests
  green; e2e `rust_project_extension_trust_gate` +
  `rust_extension_missing_bin_clean_error_others_load` still green (no
  behavior change beyond the new rejections). CI 7/7 green
  (run 46253428708).
- **L20** (2026-11-29): WP-1209 delivered — PR #196
  (`feat/wp-1209-port-hello`, stack #192 on #195): the first port
  (ADR 0005) — `core-ext/hello` (a new workspace member), the upstream
  `hello.ts` as a cdylib — the smallest end-to-end proof of the core
  chain (cdylib → `pi-ext` core target → dlopen). Tool parity with
  `hello.ts` field for field (name `hello`, label `Hello`, description
  `A simple greeting tool`, parameters one required `name: string`
  (`description: "Name to greet"`) — the TypeBox
  `Type.Object({ name: Type.String(…) })` shape — and the result one
  text block `Hello, <name>!` + `details: { greeted: <name> }`; pinned
  by the e2e's full-tool-JSON + full-result-JSON assertions). Shape =
  the WP-1206 example as the clean minimal reference for the remaining
  ports (WP-1212–1216): `pi_ext_core_init_v1` entry, the `Extension`
  trait on the vtable transport, state behind `user_data` (none —
  stateless), no demo cruft / panic scaffolding; deps `pi-ext` +
  `serde_json` only (what the example cdylib uses; `libloading`
  dev-dep for the host). e2e (the WP-1206 test-host style):
  `core-ext/hello/tests/host.rs` dlopens the cdylib — the same scenario
  as the unmodified original's `extension_tool_call` step
  (`{"name": "bridge"}` → exactly `Hello, bridge!` + the `details`);
  A/B baseline: the TS original still green through the sidecar
  (`bridge_scenario_end_to_end`, untouched). The in-core e2e (loading
  through the real core) arrives with WP-1210. Full workspace suite
  green (568 passed), `cargo fmt` clean, clippy no new warnings (the
  hello crate lints clean; the CI clippy scope — `cargo clippy
  --all-targets` on the root package — is unchanged; `pi-ext`'s
  pre-existing lints are outside that scope and untouched). Docs: test
  matrix `docs/tests/hello-core-host.md` (T-01…T-03), the
  first-production-port pointer in `docs/core-extension-abi.md`'s
  Example section. E1S4 at 1/6, next: WP-1210 (or the next E1S story).
  CI 7/7 green (run 46258341829).
- **L21** (2026-11-29): WP-1209 bug-review fixes 1–3 (PR #196 review
  round):
  1. **HIGH — CI never built or tested the `hello` crate** (nor
     `pi-ext`, nor the example cdylib): the root `Cargo.toml` is a
     non-virtual manifest (root package + `[workspace]`), so the CI jobs'
     bare `cargo build` / `cargo test` / `cargo clippy --all-targets`
     covered only the root package — the WP's central dlopen e2e ran
     locally only. Fixed in `.github/workflows/ci.yml`: test job →
     `cargo build --workspace` + `cargo test --workspace`, clippy job →
     `cargo clippy --workspace --all-targets` (the hello e2e now runs in
     CI on all three OSes). `release.yml` unchanged (it builds the root
     binary + the provider plugins — the core-ext crates are WP-1210's
     in-core loading, out of scope); the bench + fresh-clone `cargo
     build --release` stay root-only on purpose (they bench/smoke the
     `pi-rust` binary per the README; the workspace debug build is
     covered by the test job). Consequence of the wider clippy scope:
     `pi-ext`'s `core::init` carried a pre-existing error
     (`not_unsafe_ptr_arg_deref` — correctness lint, deny-by-default: a
     safe pub fn dereferenced the host's raw vtable pointer) → now
     `unsafe fn` (the contract is its `# Safety` doc); the cdylib
     entries are now `unsafe extern "C" fn` (the shape the test hosts
     and the provider-plugin loader already type the symbol; the C ABI
     is unchanged — the ABI doc is in C). The wider scope also surfaced
     four pre-existing trivial lints in the test hosts (three
     `clone_on_copy` on the `Copy` callback table, one rustdoc list
     item) — removed. First CI run with the new scope (46280449031) then
     exposed a second class of hole: the dlopen test hosts had only
     ever compiled on aarch64 (this machine) — on x86_64, `CString
     ::as_ptr()` (`*const c_char` = `*const i8`) mismatches the vtable's
     `*const u8` slots (E0308 in both test files). Fixed with the same
     portable byte-pointer pattern pi-ext's `CStr8` already uses (a
     test-local `Cstr8` wrapper around each host's `cstr()` helper —
     all call sites unchanged), and the missing `#[allow
     (clippy::unnecessary_cast)]` on `CStr8` itself (the cast is a
     no-op where `c_char` is already `u8`) — one pre-existing warning
     gone (17 → 16). Verified with `cargo check --workspace
     --all-targets --target x86_64-unknown-linux-gnu` (0 errors) before
     pushing. `pi-ext`'s 16 pre-existing warnings (11 let-else,
     4 enum size, 1 `Option::map`) + the root trust-test
     `unused_mut` remain: they print under the wider scope, don't fail
     the job (no `-D warnings`), and are out of scope here.
  2. **MED — the `hello` handler had no input validation**
     (`core-ext/hello/src/lib.rs`): a missing/non-string `name` yielded
     a SUCCESS `Hello, !` + `details {"greeted":""}` (the
     `unwrap_or_default` was copied from the WP-1206 example `echo`),
     while the upstream original rejects it (zod required; the
     in-process core returns a validation error). Now `name` is
     required — the handler's `Err` becomes an `isError` tool result
     (text = `hello: missing or non-string 'name'` — the in-process
     error convention, the same shape the dispatch converts the
     upstream's throws into). The example's `echo`
     (`examples/pi-ext-core-example/src/lib.rs`) got the same fix: same
     anti-pattern, and the example is the reference the next five ports
     (WP-1212–1216) copy — a silently-accepting demo tool would have
     inherited the bug (the demo's intentional `boom` panic scaffolding
     stays).
  3. **LOW — the e2e covered only the happy path**
     (`core-ext/hello/tests/host.rs`): after the happy call,
     `invoke_tool("hello", {})` → assert the `isError` result, then
     re-run the happy call → assert the extension survived the error
     call (the next five ports inherit at least happy + one error).
  Tests: hello e2e T-04 (matrix `docs/tests/hello-core-host.md`,
  shutdown renumbered T-05), the example e2e's T-04 extended (matrix
  `docs/tests/pi-ext-core-host.md`: `invoke_tool("echo", {})` →
  `isError` result). Full workspace `cargo test` green, `cargo fmt` clean, clippy
  `--workspace --all-targets` 0 errors, no new warnings (the output is
  exactly the pre-existing set above).
  CI 7/7 green (run 46281964344) — the first run that
  actually compiled and tested the hello crate (and `pi-ext`, the
  example) on all three OSes.
- **L22** (2026-11-29): WP-1210 delivered — core-extension loading in
  the core (ADR 0006). The in-process core-extension machinery, with ONE
  FFI boundary owner: the host-side loader (manifest-gated `dlopen`,
  name-order load, vtable trampolines, the fault boundary) lives in
  `pi-ext/src/host.rs` (`CoreExtRegistry` + the `CoreHost` trait —
  `libloading`/`sha2` deps matching the root's versions); the root
  crate depends on `pi-ext` (`path`) and keeps the core wiring in
  `src/coreext.rs` (`find_core_ext_dir` mirroring `find_sidecar` with the
  `PI_RUST_CORE_EXT_DIR` override; `CoreExtHost` — the vtable targets
  against the real `Core`: MCP forward, TUI dialogs (blocking
  `ui_request` + `ui_response`), user messages, session entries/name,
  model/thinking via the extracted shared `set_model_apply` /
  `set_thinking_level_apply`, nested tool execution, panes). Load order
  = after config + trust resolution, before the first session event;
  the registry is the architecture order's FIRST slot (core extensions →
  sidecar → user peers) in `src/bridge.rs` (the `Owner`/`DecisionSource`
  enums unify core + peer ownership for tools/commands/shortcuts/
  providers; `request` routes `command`/`shortcut`/`extension_tool_call`/
  `provider_stream` in-process; core provider streams pump over an
  in-process channel; core panes route pane keys in-process). Fault
  boundary (ADR 0006 both halves): the cdylib catches its own panics →
  `FAULT_MARKER`, the host's `catch_unwind` backstop; a faulted
  extension is skipped for the rest of the session, the others continue;
  sha256 mismatch / missing-invalid manifest / unlisted library / wrong
  `apiVersion` are refusals (never a silent load). Rust-only rule: no TS
  extension discovered + Rust-native work present (Rust peers or packed
  `core-ext/` — the pre-scan is file-based, the dev tree's source dirs
  never trigger it) → NO Node process spawned (a run without ANY
  extensions still spawns the sidecar — its built-ins). Release:
  `release.yml` builds `hello` per non-musl target (`-p hello`), stages
  `core-ext/libpi-ext-hello.<ext>` + the generated `manifest.json`
  (name/apiVersion/sha256) into the artifact, and the smoke asserts the
  `core extension hello loaded` line (musl: absent, the D18 constraint
  — same as `providers/`); `install.sh`'s whole-tree copy unpacks it
  (doc'd). Tests: `pi-ext` host unit suite (8 tests, rustc-compiled
  raw-ABI stubs) + `tests/core_ext.rs` (4 in-core e2e with the REAL
  hello cdylib: the e2e itself, the no-Node assertion via a marker-file
  fake node, the faulted-library skip, the sha refusal). Matrices:
  `docs/tests/core_ext.md`, `docs/tests/pi-ext-host.md`. Full workspace
  suite green, `cargo fmt` clean, clippy `--workspace --all-targets` 0
  errors / no new warnings (the output is exactly the pre-existing set).
  Delivered as PR #197 (stack #192, on the WP-1209 branch): CI first
  red on Windows (the cdylib name has no `lib` prefix there — fixed in
  the test + the release staging) and one macOS flake in the pre-existing
  `tui_custom_pane_roundtrip` PTY test (a mid-run sidecar degradation
  under runner load — green on rerun, the test is untouched). CI 7/7
  green (run 46300932318).
- **L23** (2026-11-29): WP-1210 completeness gap fixes 1–2 (PR #197
  completeness review, verdict INCOMPLETE). Both gaps fixed on the same
  branch/PR.
  1. **Gap 1 — core-ext commands/shortcuts never reached the TUI
     consumers.** Dispatch was already core-first in `rt.request` (the
     headless `command`/`shortcut` path worked in-process), but the
     TUI-facing list was built ONLY from the sidecar's `ready` payload
     (`ready.commands` → the slash menu's `ext_commands`; `ready.shortcuts`
     → the keybinding loop's `ext_shortcuts`) — a core extension's
     registered command/shortcut was invisible in the `/` menu and the
     shortcut loop (typing it hit "unknown command" / fell through to a
     built-in binding) even though dispatching it would have worked. Fix:
     the registry gained `commands()`/`shortcuts()` reads (name order,
     FAULTED-skip — a faulted extension's keys/commands must be what
     `command_owner`/`shortcut_owner` would dispatch, ADR 0006 — first
     source wins a collision, the `flags` pattern); the `BridgeRuntime`
     gained `commands()`/`shortcuts()` aggregations (architecture order —
     core extensions → sidecar → user peers, each in its wire order;
     earlier source wins a name collision, one diagnostic, the
     `flags`/`model_tools` pattern); and `cli.rs` now builds the TUI's
     `ext_commands` + `ext_shortcuts` from those runtime reads instead of
     the `ready` payload alone — so a core-ext command/shortcut reaches
     the TUI through the SAME consumer path as a peer's, and dispatch of
     both still goes through `rt.request` (core-first, in-process).
     Test: `core_ext_command_and_shortcut_reach_the_tui_consumers`
     (matrix `docs/tests/bridge.md` T-14) — a REAL core-ext stub cdylib
     (rustc raw ABI, the pi-ext host-test pattern) registering `corecmd`
     + `Ctrl+Shift+K`, manifest-verified + dlopened through
     `CoreExtRegistry::load`, against a fake sidecar + fake user peer
     (the user peer duplicates the sidecar's `peercmd`): asserts the
     runtime reads = architecture order with the collision dropped, then
     feeds a `TuiApp` EXACTLY as `cli.rs` does and drives the SAME
     functions the TUI calls — the slash menu lists all three (core-ext
     first), `/corecmd` dispatches as `BridgeCommand`, and the core-ext's
     key (lowercased) dispatches as `BridgeShortcut` before any built-in
     binding. The fake v6 peer fixture gained `--command`/`--shortcut`
     (repeated) so a peer's own commands/shortcuts can be exercised.
     Sub-test while pinning: the first version of the test was FLAKY
     under the parallel suite — the process-global vtable slot
     (`install_active`) was being clobbered mid-`load` by a CONCURRENT
     `CoreExtRegistry::empty` (every other bridge test's `test_core()`
     placeholder installs into the same slot; its `initing` is `None`, so
     the in-flight extension's registration calls resolved against it and
     were silently dropped — `ext_for=None`, `cmds=[]` on the loaded
     registry). Root fix: `CoreExtRegistry::empty` NO LONGER installs
     into the slot — an empty registry resolves nothing (`ext_for` finds
     neither an extension nor an initing one), exactly like an unset
     slot, so installing it was pure clobber risk (a production
     placeholder swap must never race the startup `load` either). The
     flake is gone (10× clean parallel bridge runs).
     **Flags/events assessment (the reviewer's secondary check):** NOT
     the same hole, no fix needed. (a) Events: the send gate and fan-out
     are already core-first (`any_subscribed`/`fan_out`/`fire_forget` ask
     `self.core()` before the peers; the decision paths run
     `DecisionSource::Core` first) — a core-ext `on(event)` subscription
     already drives the same F&F/decision surface as a peer's, and there
     is no TUI consumer of the event catalog (events are not a typed
     surface). (b) Flags: `rt.flags()` already aggregates core-ext +
     peers in architecture order (core-first), but it has NO core
     consumer yet (the sidecar registers flags on the wire today; the
     cli/TUI flag surface lands with WP-1208+ per the existing comment)
     — so there is no "CLI flag surface" for a core-ext flag to be
     missing from; `get_flag` returns NULL (no occurrence) by default for
     core-ext exactly as for a peer until that surface exists. Both are
     recorded as-is in the ABI doc (the new host-side section documents
     `get_flag`'s default and the flag-surface status).
  2. **Gap 2 — docs not updated for real-core loading.**
     `docs/core-extension-abi.md` was untouched by the WP (it still
     described the host side as "target state, WP-1210" with the test
     host as the reference implementation). Added: (a) the intro now
     names the real host side — `pi-ext::host` (`CoreExtRegistry`, the
     `dlopen` host the core drives) + the core's `CoreExtHost`
     (`src/coreext.rs`), with the test host re-scoped as the cdylib-side
     reference/CI dlopen gate; (b) a new **"The host side (the core's
     loader)"** section — the real-core loading sequence (dir discovery
     `PI_RUST_CORE_EXT_DIR` → cwd-upward → exe-dir, then the manifest
     gate, then per-library name-order `dlopen`), the FAULT/sha/
     apiVersion refusal semantics (never a silent load), the
     `CoreExtRegistry` read surface + owner lookups (faulted-skip), the
     `CoreHost` vtable-target contract + threading (calling-thread,
     block-on-answer for nested tool/dialog), and the `initial_ctx` seed;
     (c) a **"The packed install layout"** subsection —
     `core-ext/libpi-ext-<name>.{so,dylib,dll}` + the documented
     `manifest.json` shape (name/`apiVersion`/sha256 per library, the
     `lib` prefix on every platform incl. the Windows rename, the
     release-payload staging per non-musl target + smoke line + musl
     absent (D18) + `install.sh`); (d) a **"Decision order & the TUI
     surface"** subsection — the registry is the architecture order's
     FIRST slot (core → sidecar → user peers) across tools/decisions/F&F/
     routed requests/providers/flags, the earlier-source-wins collision
     rule, the faulted-contributes-nothing rule, and the TUI consumers
     (slash menu + shortcut loop fed from the runtime's
     architecture-order aggregations, core panes on the pane surface);
     (e) a **"The Rust-only sidecar-skip rule"** subsection documenting
     the rule AS IMPLEMENTED in `src/cli.rs` — NO TS extension discovered
     + Rust-native work present (a Rust user peer or packed `core-ext/`
     libraries) → NO Node process; what STILL forces a spawn (any TS
     extension, or a run with no Rust-native work so the sidecar's js/ts
     built-ins keep working); the pre-scan is file-based (the dev tree's
     source dirs never trigger it). `docs/architecture.md` aligned: the
     "Extension runtime — target state (…not yet implemented)" header is
     now a status-correct section (implemented so far vs. remaining
     ports); the core-ext bullets now name `pi-ext::host`/`CoreExtHost`,
     the refusal semantics, the FIRST-slot + TUI-surface rule, and the
     sidecar-skip rule (with a link to the ABI section); the user-Rust
     "runtime half is implemented … discovery+v7 land in WP-1208" line is
     updated to implemented (WP-1207/1208); and the "Release & install"
     section now states `core-ext/` ships in the payload (hello today)
     with the smoke assertion. Drift-guard (WP-1206 discipline): the new
     documented `manifest.json` shape is pinned by
     `documented_manifest_shape_parses_and_rejects_drift` (matrix
     `docs/tests/pi-ext-host.md` T-09) — the documented example parses
     against the loader's strict `Manifest` deserialization, and an
     unknown field / missing `sha256` / missing `extensions` array each
     reject the WHOLE manifest (a drifted generator refuses loudly, never
     a silent unverified load).
  Tests: new T-14 (bridge) + T-09 (pi-ext host) pin the fixes. Full
  workspace `cargo test` green (582 passed / 0 failed — the 580 baseline +
  the 2 new tests), `cargo fmt` clean, clippy
  `--workspace --all-targets` 0 errors / no new warnings (the output is
  exactly the pre-existing set). Delivered on PR #197 (stack #192, on the
  WP-1209 branch): CI 7/7 green (run 46315000880).
- **L24** (2026-11-30): WP-1210 bug-review fixes 1–3 (PR #197 bug
  review: 3 low, no high/med). All three fixed on the same branch/PR.
  1. **Bug 1 — the TUI model picker never listed core-ext provider
     models (the WP's own comment was wrong).** `cli.rs` computed
     `extra_models` (the picker's `with_extra_models` feed — a static
     `Vec` set once) BEFORE `load_core_exts`/`set_core`: at that moment
     `rt.ext_models()` could only see the placeholder's EMPTY core slot,
     so the core-ext merge was always empty and a core extension's
     registered provider models never appeared in the picker. Fix:
     `extra_models` is now built in two stages — the core-native
     models.json + plugin models first, and the `rt.ext_models()` merge
     (the runtime's architecture-order aggregation, the same seam as
     commands/shortcuts) moved to immediately AFTER the `set_core`
     startup step — the TUI is constructed after that, so the picker
     sees them. The stale comment claiming the pre-load order was fine
     is replaced by the corrected note. Test pins: (a) the pi-ext
     `loads_manifest_verified_library_in_name_order` (matrix
     `docs/tests/pi-ext-host.md` T-01) now asserts the REGISTRY-level
     seam — after load, `reg.ext_models()` carries the stub's
     `stubprov/m1` (the value the cli merges); (b) NEW
     `core_ext_provider_model_reaches_the_model_picker` (matrix
     `docs/tests/bridge.md` T-15) — a REAL core-ext stub cdylib
     registering provider model `stubprov/m1` (with `api` — the merge
     parses against the registry `Model` shape), manifest-verified +
     dlopened; the runtime (placeholder core slot + dead sidecar) gets
     `rt.set_core(reg)` and the cli's exact merge expression, read
     AFTER `set_core`, must contain the model; a `TuiApp` fed with those
     `extra_models` lists `stubprov/m1` in the opened model picker.
  2. **Bug 2 — host-side fault diagnostics printed to raw stderr (TUI
     frame corruption on a mid-session fault).** The `mark_faulted`
     line, the init-unwind line and the three collision lines
     (`flags`/`commands`/`shortcuts`) used `eprintln!`; in TUI mode the
     process stderr targets the terminal the TUI renders into. Fix: a
     new `CoreHost::log(&self, line)` seam on the trait (default
     `eprintln!` — non-TUI hosts); `CoreExtRegistry` now holds the host
     as an `Arc` (every loaded `CoreExt` keeps a clone, so
     `mark_faulted` needs no registry back-pointer); ALL FIVE host-side
     diagnostic lines route through `host.log`; the core's
     `CoreExtHost` overrides `log` to `crate::corelog` (the core's log
     line sink — stderr headless, the TUI log file in TUI mode, the
     same path the sidecar/peer diagnostics take). Eprintln sweep of
     the host/loader path: `pi-ext/src/host.rs` 5/5 routed (256,
     904, 1053, 1080, 1104 — pre-fix line numbers), `src/coreext.rs`
     had none (already all `corelog::line`). Test pins: NEW
     `fault_line_goes_through_the_host_log_seam` +
     `collision_lines_go_through_the_host_log_seam` (matrix T-10/T-11)
     — a capturing `CoreHost` asserts the fault line (the panicking
     `boomtool` → `FAULT_MARKER` → `mark_faulted`) and the
     flag+command collision lines arrive via `log`, never raw stderr.
  3. **Bug 3 — a broken `PI_RUST_CORE_EXT_DIR` override was silently
     ignored.** `find_core_ext_dir` was `pb.is_dir().then_some(pb)` — a
     nonexistent/typo'd dir yielded `None` (empty registry, ZERO
     diagnostics, and the normal discovery was skipped entirely, since
     the env-var branch returned early). Fix: when the var is SET but
     the path is not a usable dir, emit ONE corelog line
     (`PI_RUST_CORE_EXT_DIR=… is not a directory — no core extensions
     loaded` — the `find_sidecar` diagnostic style: the fact + the var
     name) and let the normal discovery (cwd-upward, executable dir)
     proceed below. Test pins: (a) NEW in-crate
     `coreext::tests::broken_core_ext_dir_override_logs_and_falls_back`
     — bad env var + a captured corelog file (the sink swap serialized
     on a new shared `corelog::SINK_LOCK`, which also replaced the
     bridge test module's local lock): asserts the diagnostic AND that
     discovery STILL PROCEEDS (it returns the repo dev tree's
     `core-ext/` dir from the cwd-upward walk); (b) NEW e2e
     `broken_core_ext_dir_override_logs_and_run_continues` (matrix
     `docs/tests/core_ext.md` T-05) — the real binary with the var
     pointed at a nonexistent dir + a clean cwd: exit 0 (the run
     continues without core extensions) and the diagnostic on stderr.
  Docs: `docs/core-extension-abi.md` — the `CoreHost` list gains the
  `log` seam (fault/collision/init-unwind lines via the seam; the
  core's corelog routing, the TUI-frame rationale); the
  `PI_RUST_CORE_EXT_DIR` bullet gains the set-but-broken diagnostic +
  fallback-to-discovery behavior; the TUI-surface paragraph gains the
  model picker's `ext_models` after-`set_core` merge. Matrices:
  T-01/T-10/T-11 (`docs/tests/pi-ext-host.md`), T-15
  (`docs/tests/bridge.md`), T-05 (`docs/tests/core_ext.md`).
  **CI flake fix (found on the first run, 46326463170):** the macOS job
  went red in the PRE-EXISTING `hello_e2e_through_the_real_core` — each
  of the four `packed_hello` e2e tests spawns its own `cargo build -p
  hello` child into the SHARED target dir, and a sibling cargo
  mid-rebuild left `target/debug` without the cdylib while the other
  tests checked it (their build exits 0, the artifact momentarily
  absent — the sibling builds settled it ~0.4 s later; the same suite
  shape flaked before: the L22-era windows run 46299372298 hit the
  family on all four tests). Fix (test hygiene, no behavior change):
  the ensure-build in `packed_hello` is now serialized on a process
  lock (at the check-after-build no sibling cargo can be mid-rebuild)
  with ONE retry if the artifact is still missing after a successful
  build.
  Tests: full workspace `cargo test` green (587 passed / 0 failed — the
  582 baseline + the 5 new tests), `cargo fmt` clean, clippy
  `--workspace --all-targets` 0 errors / no new warnings (the output is
  exactly the pre-existing set: the `pi-ext` core.rs/wire let-else +
  size warnings and the trust-test unused-mut). Delivered on PR #197
  (stack #192, on the WP-1209 branch): CI 7/7 green (run 46329181823)
  — the first run (46326463170) was red on macOS only, the pre-existing
  hello-e2e shared-target-dir race (fixed in the follow-up test commit,
  see the flake note above).
- **L25** (2026-11-30): WP-1211 delivered — mixed session + bench
  re-check (E1S3's last acceptance half). All three extension sources in
  ONE session, proven end-to-end against the real binary
  (`tests/mixed_session.rs`, matrix `docs/tests/mixed_session.md`):
  a TS extension (`tests/fixtures/mixed-hello.ts` via the sidecar —
  registers `hello` + `ts_greet`; its `tool_call` handler adds
  `sidecar_touched: true` in place when the input carries a `gate`), a
  Rust user extension (the `pi-ext-demo` bridge subprocess, discovered
  through its `pi-ext.toml` manifest, CLI scope) and the core
  extensions (the real `hello` cdylib + a NEW `gate` cdylib fixture —
  `tests/fixtures/core-ext-gate`, a workspace member that subscribes
  `tool_call` and blocks on `input.gate == "block"` — packed into a
  `core-ext/` layout via `PI_RUST_CORE_EXT_DIR`). T-01/T-02: tools from
  all three sources callable in one run (`hello` → the core extension —
  the session toolResult carries its `details {greeted}`, pinning the
  in-process responder; `ts_greet` → the sidecar; `ask` → the Rust
  peer's dialog tool, headless no-UI default `declined`, no dialog
  crosses the bridge) and the `hello` NAME collision across all three
  sources: the earlier source (the core extension) wins, the sidecar's
  and the peer's tools are dropped with the once-per-collision
  diagnostics. T-03/T-04: the decision combination ORDER (core-ext first
  → sidecar → user peer) with first-block-wins — the core gate blocks a
  flagged `tool_call` (the sidecar's transform never applied, the peer
  never asked — the short-circuit is observable in the final input), and
  when it passes the sidecar's transform threads through while the Rust
  peer's null response contributes nothing (the final input is EXACTLY
  `{command, gate, sidecar_touched}`; the transformed input executes).
  D1 performance re-check (measure only — optimization out of scope):
  the `--bench` loop re-pointed at a Rust extension peer with NO core
  change (with only a Rust peer discovered the Rust-only rule skips the
  sidecar, so the existing 200 `before_agent_start` cycles round-trip to
  the Rust peer). The CI bench job now runs TWO benches (sidecar + Rust
  peer — `--extension-dir bench-peer`, a generated `pi-ext.toml` pointing
  at `target/release/pi-ext-demo`; a new release build step for the demo
  bin), each 3 samples, compared by per-metric median with the EXISTING
  direction-aware band (`*_per_sec` → lower bound). New baseline key
  `rust_peer_bridge_events_per_sec` (the `_per_sec` suffix keeps it on
  the throughput direction). First run (46338082806) seeded the baseline
  with the local 3-sample median (20702.2 / 22203.4 / 22805.7 →
  22203.4) and went red on that metric only (the local box runs the Rust
  round-trip ~2.5x faster than the shared runner); the baseline was
  refreshed to the runner's 3-sample median **8675.5 events/s** (the
  WP-905 method: baseline = median of three same-code runner samples)
  and the re-run is green. The D1 number: on the shared runner the Rust
  v6 peer (8675.5/s) MATCHES the Node sidecar (9051.6/s) for
  `before_agent_start` decision round-trips — the Rust-only bench cold
  start stays far below the sidecar's (~2 ms vs ~1.2 s, no Node
  process). Delivered on PR #198 (stack #192, on the WP-1210 branch):
  CI 7/7 green (run 46338867267) — the first run (46338082806) was red
  on the bench job only, the local-vs-runner baseline seeding above
  (fixed by the baseline-refresh commit). Tests: full workspace
  `cargo test` green (589 passed / 0 failed — the 587 baseline + the 2
  new mixed-session tests), `cargo fmt` clean, clippy
  `--workspace --all-targets` 0 errors / no new warnings (the output is
  exactly the pre-existing set).
- **L26** (2026-11-30): WP-1212 delivered — port `permission-gate`
  (the first E1S4 port, ADR 0005). `core-ext/permission-gate` (a new
  workspace member, cdylib): the upstream `permission-gate.ts` with
  byte-parity on its observable surface — the exact three dangerous
  patterns (case-insensitive; a hand-rolled per-character port of the
  fixed regex set — no `regex` dependency: JS `\b`/`\s`/`.` semantics
  replicated, incl. `.` NOT crossing line terminators; a 38-case
  parity matrix verified against the UNMODIFIED upstream patterns in
  Node, quirks copied: `rm -ri x` matches — the `f` in `-rf?` is
  optional — while `rm -f` alone / `rm -fr` / `srm` do not, `insudo`
  / `sudoer` do not, `chmod 666\n777` (line break) / `chmodx 777` do
  not, `chmod 1777` (substring) does); scoping = the `bash` tool's
  `tool_call` only (any other tool is a pass-through, never a block);
  the headless default blocks with the exact
  `Dangerous command blocked (no UI for confirmation)` (`ctx.has_ui`
  from the core's seed — headless never even attempts the dialog); the
  dialog is the original's byte-for-byte prompt (U+26A0 U+FE0F +
  `Dangerous command: … Allow?`) with options `["Yes", "No"]` — `Yes`
  → no decision (the tool proceeds), anything else (`No` / dismissed /
  the host's no-answer default) → `Blocked by user`; the decision
  payload is the wire `tool_call` result (`{block, reason}` / `null`,
  `input` never mutated). NO framework change: the WP-1210 seam
  already renders core-ext `ui.select` in TUI mode and answers the
  upstream no-UI default headless (verified end to end); the one
  port-side mechanism is driving the dialog future from the SYNC
  decision handler with a single manual poll (the core target's dialog
  future completes in one poll — the host's `ui_request` call is the
  side that blocks, the ABI threading contract) — the reference
  pattern WP-1213–1216 copy. E2E (the same scenarios as the
  unmodified original): the dlopen host (headless cycle: the original
  scenario's `sudo true` → the exact no-UI reason, zero `ui_request`s;
  dialog cycle at the seam with a scripted `extension_ui_response`:
  `Yes` → no block + the captured exact prompt/options, `No` /
  `cancelled` → `Blocked by user`; two init cycles prove the seed
  switch) + the real core (`tests/core_ext.rs` G-01: `sudo true` AND
  `rm -rf <victim>` blocked with the exact reason, the victim dir
  still exists — the tool did NOT execute; G-02: a safe bash command
  passes and executes for real) + the A/B baseline
  (`bridge_scenario_end_to_end`, the TS original through the sidecar,
  untouched, green). The original's TUI scenario is the generic dialog
  round-trip (no permission-gate-specific PTY scenario exists in
  `tests/`), so the dialog half is pinned at the seam — noted in the
  PR. Release payload: both crates built/staged per non-musl target
  (cargo's underscored artifact `libpermission_gate.<ext>` renamed
  into the dash convention `libpi-ext-permission-gate.<ext>` — the
  `lib` prefix on every platform), the manifest carries BOTH
  libraries with per-library sha256, the smoke asserts both load
  lines; non-musl scope unchanged (D18). Docs: README (the bundled
  core-ext list), `core-extension-abi.md` (packed layout example),
  matrices (`core_ext.md` G-01/G-02, new
  `permission-gate-core-host.md`), the ci.yml comment. Windows fix
  (first run red there only, 46352490776): G-02's execution proof was
  a `touch <marker>` marker file — Git Bash (the Windows bash tool)
  does not translate a backslashed path in a command string, so it is
  now the recorded output of `echo gate-safe-ok` (no path); G-01's
  `rm -rf` target is forward-slash (Git Bash's `/c/…` translation) so
  a gate FAILURE on Windows would actually hit the real victim dir.
  Delivered on PR #199 (stack #192, on the WP-1211 branch): CI 7/7
  green (run 46354149405) — the first run (46352490776) was red on
  windows only (the Git Bash path issue above, fixed in the follow-up
  commit). Tests: full workspace `cargo test` green (597 passed /
  0 failed — the 589 baseline + the 8 new), `cargo fmt` clean, clippy
  `--workspace --all-targets` 0 errors / no new warnings (the output
  is exactly the pre-existing set). E1S4 at 2/6 (hello +
  permission-gate ported), next: WP-1213 (`claude-rules`).

- **L27** (2026-11-30): WP-1213 delivered — port `claude-rules`
  (the second E1S4 port, ADR 0005) — the FILE-I/O +
  PROMPT-INJECTION reference port. `core-ext/claude-rules` (a new
  workspace member, cdylib): the upstream `claude-rules.ts` with
  byte-parity on its observable surface — (1) the WALK: the original's
  EXACT recursive scan of `<ctx.cwd>/.claude/rules` on `session_start`
  — `read_dir`/`readdirSync` OS dirent order (UNSORTED — the system
  prompt is a function of the same file set), depth-first in entry
  order, dirs recurse, regular files listed when the name ends in
  `.md` (case-sensitive: `.MD` out, a bare `.md` and hidden
  `.hidden.md` in), symlinks (file/dir/broken) skipped and never
  followed (dirent types only — the original's `withFileTypes`
  `isDirectory()`/`isFile()`), a missing dir → empty list (no notify,
  no injection); file CONTENTS are never read (names only — the agent
  loads a rule with the read tool), so unreadable/huge/non-UTF-8 files
  are listed like any other by name; documented divergences (needs a
  permission-denied / non-UTF-8 entry — unreachable by any fixture):
  an unreadable SUBDIR makes the original's `readdirSync` THROW
  (previous state stands); the port skips the subtree and keeps
  walking; a non-UTF-8 NAME is rendered lossy by the original, skipped
  by the port. (2) THE STATE (the reference pattern for WP-1214–1216):
  the collected rules-dir-relative paths (slash-joined) in the
  extension's `user_data`-backed instance field — a
  `Mutex<Vec<String>>` written on every `session_start` (rescanned
  unconditionally), read on `before_agent_start`; the original's
  `rulesDir` closure variable is dead state — not ported. (3) THE
  NOTIFY: only when rules are found — the original's EXACT
  `ui.notify` `Found N rule(s) in .claude/rules/` (kind `info`).
  (4) THE INJECTION: the original's EXACT append to
  `event.systemPrompt` — `"\n\n## Project Rules\n\nThe following
  project rules are available in .claude/rules/:\n\n"` + one
  `- .claude/rules/<relative path>` bullet per file (walk order) +
  `"\n\nWhen working on tasks related to these rules, use the read
  tool to load the relevant rule files for guidance.\n"`; no rules →
  no decision. TWO core-side seams completed for the port:
  (a) PROMPT INJECTION (1:1 map of the original's `event.systemPrompt`
  getter): the `BeforeAgentStartEvent` now carries
  `system_prompt: Option<String>`, filled from the command's
  top-level `systemPrompt` field by the SHARED dispatch core (both
  transports — the bridge threads each peer's returned prompt into
  the next peer's line, so "earlier handler changes" are visible);
  the handler returns the FULL prompt (the core replaces, per the
  existing contract). (b) THE `ui.notify` SEAM: a core-ext fire-and-
  forget `notify` was dropped on BOTH sides before (TUI: the raw
  request reached the dialog channel, which ignores non-dialogs;
  headless: silent) — it now lands in the event log as the sidecar
  F&F shape (`kind: "notify"`): the TUI renders it in the transcript
  (`ℹ <message>`), headless emits the NDJSON stdout line. ONE
  LATENT ABI BUG FOUND AND FIXED (the first port that calls a host
  vtable function AFTER init — claude-rules' `session_start` notify —
  segfaulted the core): `CoreExtRegistry::load` built `PiCoreApi` as a
  STACK LOCAL; the cdylib stores a `&'static` reference into it (the
  documented lifetime extension) — the first post-`load` vtable call
  read freed stack. The vtable (+ the seed string its
  `initial_ctx` points at) now lives in the `CoreExt` the registry
  owns (process-lifetime, `CoreExtApi`), with
  `unsafe impl Send/Sync for PiCoreApi` (the slots are `extern "C" fn`
  pointers; the seed pointer is init-call-only) and the ABI doc's
  init sequence carries the contract. E2E (the same scenarios as the
  unmodified original): the dlopen host (cycle 1 = the original T5
  fixture: subscriptions `["session_start", "before_agent_start"]`,
  the EXACT notify `Found 1 rule(s) in .claude/rules/` (wire:
  `method: "notify"`, `notifyType: "info"`), the BYTE-FOR-BYTE
  injection on `systemPrompt: "BASE PROMPT"`; cycle 2 = rules dir
  ABSENT: zero `ui_request`s, decision `{}`; cycle 3 = rules dir
  EMPTY: the same; cycle 4 = the recursive walk: nested
  `sub/nested.md` listed with its slash-joined path, the section
  header/footer byte-exact) + the real core (`tests/core_ext.rs`
  R-01: the original T5 scenario against the real binary — the load
  line, the `kind: "notify"` stdout line with the exact text, the
  `before_agent_start` response `systemPrompt` ENDING with the
  byte-exact section, no `extension_error`; R-02: no rules dir → no
  notify, decision response without `systemPrompt`) + the A/B
  baseline (`claude_rules_system_prompt_injection`, the TS original
  through the sidecar, untouched, green). Unit: the walk parity
  matrix (filter/recursion/symlinks/absent/empty), the byte-exact
  injection, no-rules-no-decision, the session-state carry (the
  reference pattern). Release payload: the third crate in the
  `core-ext/` payload (non-musl scope unchanged, D18) — build loop +
  staging (the manifest now ACCUMULATES per-library entries instead of
  the per-name shell variables — the E1S4 ports scale), the smoke
  asserts all three load lines. Docs: README (the bundled core-ext
  list), `core-extension-abi.md` (the vtable lifetime contract),
  `bridge-protocol.md` (the `event.system_prompt` map), matrices
  (`core_ext.md` R-01/R-02, new `claude-rules-core-host.md`).
  Delivered on PR #200 (stack #192, on the WP-1212 branch): CI 7/7
  green (run 46377734723) — the first run (46377158841) was red on
  build (x86_64 + macOS): `CString::as_ptr()` is `*const c_char` —
  i8 on x86_64, u8 on aarch64/Windows — so the vtable's `*const u8`
  `initial_ctx` field only type-checked on the aarch64 dev box; fixed
  with `as_bytes_with_nul().as_ptr()` (target-independent). Tests:
  full workspace `cargo test` green, `cargo fmt` clean, clippy
  `--workspace --all-targets` 0 errors / no NEW warnings (the output
  is the pre-existing set). E1S4 at 3/6 (hello + permission-gate +
  claude-rules ported), next: WP-1214 (`prompt-customizer`).
- **L28** (2026-11-30): WP-1213 bug-review fix 1 — the HEADLESS
  `notify` event shape. Bug (from the WP-1213 bug review): the
  core-ext `notify` seam (L27) emitted `kind: "notify"` in BOTH
  modes, but the sidecar's `extension_ui_request` handling is
  MODE-DEPENDENT — the TUI arm → `kind: "notify"` (the transcript
  line), the headless arm → `ui_default`'s generic no-UI request
  line (`kind: "extension_ui_request"`, `response: null`) — so the
  SAME logical event (an extension notified) had TWO shapes on the
  headless NDJSON surface depending on the source (TS ext via the
  sidecar → `extension_ui_request`, core-ext → `notify`). Shape
  decision — OPTION (a), change the smaller side: the sidecar's
  headless arm is the EXISTING wire surface (the 59+ test e2e matrix
  + user tooling parsing the NDJSON; the WP-1210 "sidecar unchanged"
  territory) — the sidecar stays untouched. Instead the NEW core-ext
  seam's headless arm (`src/coreext.rs` `ui_request`) now logs the
  SAME line the sidecar's headless arm emits — the parity-correct
  answer, because the sidecar's headless arm is itself just the
  generic F&F request log (a `ui_request` with no UI to answer; the
  core-ext notify is the same thing): `kind: "extension_ui_request"`,
  `method: "notify"`, `response: null` — ONE headless shape for "an
  extension UI request with no UI to answer" (a TS or a core
  extension). The TUI arm keeps `kind: "notify"` (the transcript's
  `ℹ <message>` — the sidecar's TUI arm emits the same shape; the
  TUI path is unaffected, `ff_events_render_in_tui` green). Re-pinned:
  R-01 (the `kind: "extension_ui_request"` + `method: "notify"` +
  `response: null` line with the exact message), R-02 (the no-notify
  guard against the new shape), the `core_ext.md` matrix R-01/R-02,
  the ABI doc's `ui_request` line, the PR #200 body (no deliberate
  divergence — the headless surface is now one shape). Note (env,
  not code): the worktree's `upstream/` (gitignored, untracked) had
  been cleaned up by an earlier session — the real-sidecar tests
  failed locally on the CLEAN HEAD (`sidecar init failed` —
  `upstream/packages/coding-agent/dist` missing; CI clones its own,
  unaffected); restored with a symlink to the main repo's built tree
  (dev-box local only, gitignored, never committed). Tests: full
  workspace `cargo test --no-fail-fast` green (606 passed / 0 failed
  — the 606 baseline, re-pinned assertions only), `cargo fmt` clean,
  clippy `--workspace --all-targets` 0 errors / no NEW warnings (the
  warning set diffed against the clean HEAD: identical).
- **L29** (2026-11-30): WP-1214 delivered — `prompt-customizer`
  ported (the `systemPromptOptions.sections` reference port — the
  first E1S4 port to read the core's `BuildSystemPromptOptions`
  snapshot and write a prompt section). Port (`core-ext/prompt-customizer`,
  cdylib, stateless): the original's EXACT tool→line map (read → 2
  lines, bash/edit/write → 1 each — byte-for-byte incl. backticks,
  the original's if-chain order), the skills line
  (`- Available skills: <names>`, non-empty `skills` only), the
  SET/DELETE semantics (guidance non-empty → `sections.tool_guidance`
  assigned — overwrite, never merge; empty → the key DELETED — the
  wire's `null` value), the per-turn timing (re-computed from the
  FRESH options on every `before_agent_start` — no session state; the
  snapshot reflects the CURRENT active tools — `set_active_tools` is
  a reserved no-op in v1). Documented
  divergence (unreachable by a core fixture): a skill without a
  string `name` is dropped (the original would render an empty slot).
  Core-side seam (the `systemPromptOptions` surface for core
  extensions): `BeforeAgentStartEvent` now carries
  `system_prompt_options` (the command's top-level
  `systemPromptOptions` field, filled by the shared dispatch core for
  BOTH transports — the same seam pattern as WP-1213's
  `system_prompt`); `BeforeAgentStartResult` now carries `sections`
  (string = SET, `null` = DELETE) — the 1:1 map of the original's
  in-place `event.systemPromptOptions.sections` mutation (the Rust
  handler cannot mutate the borrowed event); the agent loop applies
  the patch (a forced `systemPrompt` is opaque and wins — upstream
  precedence — otherwise each set section renders into the run's
  prompt in the upstream custom-section wrap
  `<name>\ncontent\n</name>`, appended after the base); the core now
  sends `skills` in `systemPromptOptions` (the upstream Skill shape
  subset the core has: name/description/filePath/baseDir — previously
  only cwd/selectedTools/sections); the N-source bridge threads the
  accumulated section set/delete into each subsequent source's
  `systemPromptOptions.sections` (upstream: the handlers share the
  one options object) and accumulates the patches in order in the
  combined answer. E2E: C-01
  (`prompt_customizer_renders_tool_guidance_in_the_real_core`,
  real binary + manifest gate, two turns + one discovered skill —
  the fresh options on the wire + the byte-exact `tool_guidance`
  per turn); the DELETED path is unreachable in the real core by
  construction (the built-ins are always active) — pinned at the
  dlopen host (H-01..H-04: subscription parity, the byte-exact SET,
  the per-turn freshness at the ABI boundary, the delete in all
  three option shapes, the partial selection) + the port's unit
  tests (T-01..T-06) + `agent.rs`' `wp1214_sections_tests` (the
  core's set/delete rendering, byte-exact). A/B baseline:
  `before_agent_start_system_prompt_options` (the unmodified TS
  original through the sidecar) untouched, green. Release payload:
  the FOURTH crate in the `core-ext/` payload (release.yml build +
  staging/manifest loops + the smoke asserts all four load lines;
  non-musl scope unchanged, D18). Docs: README (the bundled
  core-ext list), `bridge-protocol.md` (the event's
  `system_prompt_options`, the result's `sections` patch, the
  threading, the rendering + precedence), matrices (`core_ext.md`
  C-01 + the fourth build lock, new
  `prompt-customizer-core-host.md`). Delivered on PR #201 (stack
  #192, on the WP-1213 branch): CI 7/7 green (run 46414504646).
  Tests: full workspace `cargo test --no-fail-fast` 617 passed / 0
  failed (2 ignored) — the 606 baseline + 11 new (6 port unit, 1
  port host, 1 real-core e2e, 3 core-rendering unit), `cargo fmt`
  clean, clippy `--workspace --all-targets` 0 errors / no NEW
  warnings (the output is exactly the pre-existing set). E1S4 at
  4/6 (hello + permission-gate + claude-rules + prompt-customizer
  ported), next: WP-1215 (`plan-mode-guide`).
- **L30** (2026-11-30): WP-1214 bug-review fixes 1–2 (PR #201 bug
  review: 2 low + 1 pre-existing med — the latter recorded as L31,
  NOT fixed). Both fixed on the same branch/PR.
  1. **Bug 1 — an empty-string section SET rendered a blank tag.**
     `apply_prompt_sections` (`src/agent.rs`) rendered ANY string
     value: a core-ext `sections: {"tool_guidance": ""}` (legal via
     the typed `BeforeAgentStartResult`) produced a stray
     `<tool_guidance>\n\n</tool_guidance>` wrap + a doubled blank
     line in the run's system prompt. Upstream admits only truthy
     content (`buildSystemPromptSections`: `if (content)
     promptSections[name] = content`; `getSystemMessageText`
     filters empty parts). Fix: the SET arm now filters empty
     strings (`content.as_str().filter(|c| !c.is_empty())`) — an
     empty SET behaves as upstream (the section is not rendered);
     null=delete and non-empty=set unchanged. Test: NEW
     `wp1214_sections_tests::empty_string_set_is_dropped`
     (`src/agent.rs`) — an empty-string section renders NO tag (not
     even a blank one); a null still deletes; a non-empty still
     renders (mixed map, byte-exact).
  2. **Bug 2 — the "mid-session `set_active_tools` changes the next
     turn's guidance" doc claim was false.** `set_active_tools` is a
     reserved no-op in the core today (`src/coreext.rs` — reserved
     in v1) — the active set does not actually change mid-session.
     Corrected every occurrence to the truth (the core rebuilds the
     `systemPromptOptions` snapshot FRESH each run, so the guidance
     reflects the CURRENT active tools; when `set_active_tools`
     gets a real implementation, the fresh-snapshot design picks it
     up with no port change): `src/agent.rs` (the fresh-build
     comment), `docs/bridge-protocol.md` (the
     `before_agent_start` note),
     `core-ext/prompt-customizer/src/lib.rs` (module doc + the
     freshness test comment),
     `core-ext/prompt-customizer/tests/host.rs` (the ABI freshness
     comment), `tests/core_ext.rs` (the C-01 doc),
     `docs/tests/core_ext.md` (C-01),
     `docs/tests/prompt-customizer-core-host.md` (T-05), the L29
     clause, and the PR #201 body (the parity table). The port's
     parity-relevant claim is unchanged: stateless, reads the FRESH
     options every turn. No behavior change; `set_active_tools`
     intentionally NOT implemented (out of scope).
  Tests: full workspace `cargo test --no-fail-fast` green (618
  passed / 0 failed — the 617 baseline + 1 new), `cargo fmt`
  clean, clippy `--workspace --all-targets` 0 errors / no NEW
  warnings (the warnings are all in `pi-ext` + `tests/trust.rs` —
  the pre-existing set).
- **L31** (2026-11-30): KNOWN PRE-EXISTING BUG (found by the
  WP-1214 bug review; NOT fixed — outside this WP's diff, and the
  "sidecar unchanged" invariant is load-bearing for the review
  gate). `sidecar/bridge.mjs:933-937` (the
  `before_agent_start` `finalPrompt` resolution, from 109a338
  "GAP A", unchanged by WP-1214): when the threaded
  `command.systemPrompt` is an extension-FORCED prompt (e.g. the
  claude-rules core-ext's returned `systemPrompt`, which the
  N-source bridge threads as the next source's `systemPrompt` —
  `decision_before_agent_start`, `src/bridge.rs`) and a sidecar TS
  handler MUTATES the options structurally
  (`sections`/`selectedTools`/`skills`), the forced prompt is
  DROPPED — the sidecar merges the forced string into
  `forceSystemPrompt` (bridge.mjs:904-911), and the
  structural-mutation arm re-renders via
  `buildSystemPrompt({ ...opts, forceSystemPrompt: undefined })`
  (bridge.mjs:937), replacing the forced string with the freshly
  built base prompt + sections. Impact: in a multi-source
  `before_agent_start` where a sidecar TS extension also mutates
  prompt structure, a forced system prompt is lost (scenario:
  claude-rules forcing the prompt + a prompt-customizer-style TS
  section mutation in the same run). Recorded in the PR #201 body
  ("Known issues"). Suggested follow-up: a dedicated small fix WP
  (sidecar prompt-threading) once the current stack settles — the
  orchestrator's call.
- **L32** (2026-11-30): WP-1215 delivered — PR #202
  (`feat/wp-1215-port-with-deps`, stack #192 on #201): the fifth
  port (ADR 0005) + the **dependency story** — `core-ext/with-deps` (a
  new workspace member) porting the upstream `with-deps/` example
  (the extension with its own npm dependencies): the `parse_duration`
  tool field-for-field (name, label `Parse Duration`, description,
  one required `duration: string`); valid input → the original's
  `${params.duration} = ${ms(params.duration)} milliseconds` +
  `details: {}` (the f64 millisecond value: `1h` → `1h = 3600000
  milliseconds`, `90m` → `90m = 5400000 milliseconds`, `2 days` →
  `2 days = 172800000 milliseconds`, `2.5ms` → `2.5ms = 2.5
  milliseconds`); invalid input → the original's exact `ms` →
  `undefined` → `throw new Error('Invalid duration: "<input>"')`
  crossed as the in-process error convention (`isError: true` tool
  result, the message as text content); missing/non-string
  `duration` → the `hello`-style typed error (the in-process core
  rejects it). **The first core-ext crate with an external
  dependency**: `humantime` 2.4.0 (latest stable at pin time, the npm
  `ms` stand-in) declared in the crate's OWN `Cargo.toml` — the
  workspace root gains only the member entry (acceptance); core-ext
  crates are normal standalone cargo projects (own deps, own tests),
  which the crate module doc states for the next ports + the
  scaffolding WP (WP-1217). Documented `humantime` ↔ npm `ms`
  semantic deltas (crate module doc + `docs/tests/with-deps-core-
  host.md`; the acceptance inputs are byte-exact — verified against
  the real `ms@2.1.3`): more permissive (multi-component `1h30m`/
  `1h 50m`, sub-millisecond `ns`/`us`/`µs`, months, `wk`/`wks`),
  more strict (bare numbers, negative values, case-sensitive units),
  one VALUE divergence (`1M` = one minute in `ms`, one month in
  `humantime`), empty input errors on both (different messages),
  >100 chars refused by `ms` / parsed by `humantime`. The cdylib
  statically links it (`readelf`: NEEDED = libc/libm/libgcc_s only —
  no extra runtime dependency). e2e: `core-ext/with-deps/tests/
  host.rs` (the dlopen host — the tool field-for-field, the
  acceptance `1h` step, the format function, the invalid-input error,
  the missing-input typed error + survival) + `tests/core_ext.rs`
  D-01 `with_deps_parse_duration_in_the_real_core` (the real core +
  manifest gate: `1h` → `1h = 3600000 milliseconds` + invalid →
  `Invalid duration: "not-a-duration"` `isError: true`); A/B
  baseline: the unmodified original `with-deps/` (npm `ms`) still
  green through the sidecar (`bridge_scenario_end_to_end`,
  untouched). Release: `with-deps` joins the `core-ext/` payload
  like the other four (build + stage loops, deterministic manifest
  generation — the fifth entry; the cargo artifact
  `libwith_deps.<ext>` renamed to `libpi-ext-with-deps.<ext>`); the
  smoke now asserts ALL FIVE load lines; the release build resolves
  the member's own dep per target (the root manifest stays clean),
  musl still ships without `core-ext/` (D18). Docs: test matrices
  (`docs/tests/core_ext.md` D-01 + the new
  `docs/tests/with-deps-core-host.md`), the crate module doc
  dependency story. Tests: full workspace `cargo test --no-fail-
  fast` 620 passed / 0 failed — the 618 baseline (L30) + 2 new (1
  port host, 1 real-core e2e), `cargo fmt` clean, clippy
  `--workspace --all-targets` 0 errors / no NEW warnings (the
  output is exactly the pre-existing set). E1S4 at 5/6 (hello +
  permission-gate + claude-rules + prompt-customizer + with-deps
  ported), next: WP-1216 (`plan-mode-guide`). CI 7/7 green
  (run 46455286546 — attempt 1's `test / macos-latest` job was
  CANCELLED in the runner queue after 15 min (`runner_id: 0`, zero
  steps — an infrastructure gap, not a code failure); the job
  re-run passes in 4m14s, all other checks unchanged).
- **L33** (2026-11-30): WP-1215 bug review — NO code bugs (handler,
  error paths, dependency story, linkage, release wiring, e2e all
  verified); docs-only fix: the documented `humantime` ↔ npm `ms`
  delta list (crate module doc PARITY section +
  `docs/tests/with-deps-core-host.md`) was 5 items short of the
  completeness it claimed — added, all five verified against the real
  `ms@2.1.3` by the reviewer: (1) whitespace-padded inputs
  (`" 1h"`/`"1h "`, incl. nbsp — `ms` errors, anchored regex;
  `humantime` skips the whitespace), (2) leading-dot decimals (`.5s`
  = 500 in `ms`, error in `humantime`), (3) overflow-sized numbers
  (e.g. `123456789012345678901234567890s` — `ms` succeeds as JS f64,
  `humantime`'s checked arithmetic errors), (4) large-value rendering,
  inputs ≥ ~1e18 s (same value: `ms` JS exponential
  `1.8446744073709552e+22` for `18446744073709551615s`, port Rust f64
  Display `18446744073709552000000`), (5) sub-nanosecond
  `0.0000000001s` (0.1 ns — `ms` `1.0000000000000001e-7
  milliseconds`, port `0 milliseconds`, integer-ns division drops the
  sub-ns fraction).
- **L34** (2026-12-01): WP-1216 delivered — the `plan-mode` port (the
  deep-API reference, 598 lines upstream) + the porting guide that
  closes E1S4. Port: `core-ext/plan-mode` (cdylib+rlib; own `regex` dep
  for the 33 destructive + 50 safe bash allowlist patterns — one
  redirect pattern hand-written, the `regex` crate has no lookahead —
  the count corrected in L35) —
  the ONLY port exercising the full surface: `registerFlag("plan")` +
  the cli's permissive extension-flag collection (`unknownFlags`
  parity: unknown `--name[=value]` flags pass through instead of
  erroring, resolved by a new `CoreExtHost::get_flag`), commands
  `plan`/`todos`, shortcut `ctrl+alt+p`, the `tool_call` bash
  allowlist block (the original's exact reason), the
  `context_with_system` stale-plan filter (upstream `context` maps to
  the core's live event), `before_agent_start` injection
  (`[PLAN MODE ACTIVE]` / the execution context; the custom-triggered
  run's `messageType: "custom"` skips it), `turn_end`/`agent_end`
  `[DONE:n]` tracking + the `agent_end` select/editor dialogs (a
  std-only `block_on` — the core's UI round-trip is a synchronous
  vtable call), `getActiveTools`/`setActiveTools` — REAL in the core
  for the first time (vtable → `Core.active_tools` → `merged_tool_defs`
  filters the model's tool declarations; seeded at load from the
  built-ins + MCP `direct` tools), `appendEntry` + the
  session-entries resume-restore (the new `SessionStartEvent.entries`
  seam, filled by the core from the session file at the fan-out; the
  post-`plan-mode-execute` completion re-scan), `sendMessage`/
  `sendUserMessage` (`customType`/`display`/`triggerTurn`/`deliverAs`
  — the custom-triggered run: no user message, no `input` decision,
  `messageType: "custom"`), `select`/`editor`/`notify`/`setStatus`/
  `setWidget` (new `ExtensionUI::set_widget` — recorded in the TUI
  event log, the documented no-widget-area delta; theme = identity).
  Framework: every `Extension` handler + command/shortcut closure now
  receives `&Pi` (upstream's factory-captured `pi` — plan-mode's
  toggle/agent_end call pi actions from handlers), `send_message` +
  `get_active_tools`/`set_active_tools` on `Pi`/`ExtensionTransport`
  (all five earlier ports updated in-tree). Core: the
  `custom_message` entry type (`append_custom_message`, joins the
  transcript as `role: "custom"`, converted to a user message by
  `convert_to_llm`), the cli extension-flag collection, the
  `session_start` `entries` fan-out, and a wire fix the port exposed:
  the core's stored tool-call form (`input`) now deserializes into the
  wire `ToolCall` (`arguments` alias) and a filtered `context` result
  is normalized back before the provider call (before WP-1216 no
  core-ext subscribed to `context_with_system`, so the mismatch was
  latent). Tests: the original's vitest matrices 1:1 (patterns + flow
  units), `tests/host.rs` (three dlopen cycles: `--plan` flag flow,
  resume re-scan, refine-editor path), real-core e2e ×3 in
  `tests/core_ext.rs` (PM1 `--plan` flag + allowlist + the real
  `set_active_tools` target, PM2 `--command plan` toggle, PM3
  session-entries resume → `plan-complete` card persisted through the
  real `send_message` host). A/B baseline: the unmodified original
  through the sidecar (`plan_mode_command_end_to_end`) untouched.
  Release: `plan-mode` is the SIXTH crate in the `core-ext/` payload
  (build + stage loops, the sixth manifest entry, the smoke now
  asserts all six load lines). Docs: the porting guide
  (`docs/core-ext-porting-guide.md` — the per-extension mapping table,
  the general recipe, the hard parts, the documented deltas; links all
  six ports), README + architecture.md (six-crate payload), test
  matrices. E1S4 COMPLETE (6/6 ports). CI 7/7 green
  (run 46573533083).
- **L35** (2026-12-01): WP-1216 completeness review — 9 gaps, all
  test/doc completeness (no functional bugs); fixed:
  (1) broken ADR links in `docs/core-ext-porting-guide.md` (the guide
  is IN `docs/` — `../adr/` → `./adr/`, and the 0006 filename was
  wrong: `0006-core-ext-release-payload.md` doesn't exist — the real
  ADR 0006 is `0006-core-extensions-load-in-process-as-so.md`; all
  other relative links verified to resolve). (2) `docs/stability-contract.md`
  0.x record: the WP-1216 breaking `&Pi` handler-signature change
  (every `Extension` handler + `Command`/`Shortcut` handler now takes
  `&Pi` — upstream's factory-captured `pi`) got its migration note,
  matching the WP-1206 `ProviderStreamFn` entry's format. (3) scope-14
  regression pin, both directions: the stored tool-call form
  (`input` key) deserializing into the wire `ToolCall` (new
  `pi-ext/tests/wire.rs` test, the `arguments` alias) + a
  handler-returned filtered context normalizing back to the stored
  form (the inline normalize loop in `src/agent.rs` extracted to
  `normalize_stored_tool_calls`, unit-tested — assistant-only gate,
  already-stored untouched). (4) unit matrix reconciled 1:1 with the
  upstream vitest: the port was 37 units (31 patterns + 6 flow) vs the
  original's 43 cases (39 `plan-mode-utils` + 4
  `plan-mode-extension`) — the merged patterns tests split back out
  (cleanStepText 3→6, extractDoneSteps 4→8, markCompletedSteps 4→5)
  and the three missing extension-flow cases added as unit tests
  (`does_not_prompt_when_response_contains_no_plan` — agent_end → no
  select, no send; `queues_plan_refinement_as_follow_up_user_message`
  — the editor text → `sendUserMessage` followUp;
  `queues_plan_execution_as_follow_up_custom_message` — active set
  restored + `plan-mode-execute` custom message triggerTurn+followUp;
  they were previously e2e-only) via a recording
  transport+UI stand-in for the original's `setup` mock;
  `preserves_custom_active_tools_while_toggling_plan_mode` added as
  the 1:1 port of case 1 (the `echo_tool` round trip) — the suite is
  now 52 units: 43 upstream cases 1:1 + 9 port-specific pins (the 6
  pre-existing + the 3 new `todos` command format tests). (5) the
  stale "set_active_tools is a reserved no-op in v1 / the active set
  cannot change mid-session" statements fixed to the truth (the
  core-ext slot is wired to the core's active-set mechanism —
  `merged_tool_defs` filters the model's tool declarations, seeded
  from built-ins + MCP direct tools + the extensions' model-visible
  tools at load): `src/agent.rs` comment, `pi-ext/src/core.rs` vtable
  doc, `pi-ext/src/host.rs` (trait default + `active_tools` read +
  vtable shim), `pi-ext/src/pi/mod.rs` trait default,
  `core-ext/prompt-customizer` module doc,
  `docs/core-extension-abi.md`, `docs/bridge-protocol.md`,
  `docs/tests/core_ext.md` C-01 row (the WP-1214-era task-log lines
  (L29) are dated records of what was true then — left as history). (6) the `--`
  doc-vs-code on the core-ext flag scan: CODE fixed to match the doc
  + upstream (the upstream `parseArgs` STOPS the flag scan at `--` —
  everything after is positional; the pi-rust cli arm used to bail
  `unknown argument: --`) — the scan now stops at `--` (the
  permissive collection extracted to the pure `ext_flag_step`, unit
  tested: collect semantics + stop + a remainder after `--` is an
  error — pi-rust has no positional input, its prompt comes from
  `--prompt`/`--scenario`/`--template`); the user-process
  `cli_flag_value_from_args` scan already stopped at `--` (unchanged).
  (7) the `setActiveTools` last hop pinned at the unit level: the
  `merged_tool_defs` active-set filter extracted to
  `filter_active_tool_defs` + a unit test (only the active tools'
  declarations survive, order kept, unknown names match nothing,
  empty set = nothing visible) — the PM1 e2e observes the host call,
  the unit test pins the filtering. (8) pattern counts: the
  "36 destructive + 53 safe" doc claim was wrong — counted against
  the original's `utils.ts` (33 destructive — 32 regexes + the
  hand-written output-redirect — and 50 safe) and the port's
  `patterns.rs` (32 + 1 / 50 — 1:1 with the original):
  `core-ext/plan-mode/Cargo.toml` + `patterns.rs` module doc fixed.
  (9) the `todos` command output format pinned: 3 unit tests driving
  `todos_command` with the recording UI — the exact strings for no
  todos (`No todos. Create a plan first with /plan`, info), mixed
  progress (`Plan Progress:\n1. ✓ First\n2. ○ Second`) and all done
  (`1. ✓ First\n2. ✓ Second`). Docs: the PR body's unit count
  corrected (was "37 pattern + 6 flow units" — the true count: 52
  units = the original's 43 vitest cases 1:1 + 9 port pins).
  Round 2 (completeness re-review): gap 5 was not fully closed — two
  stale "set_active_tools reserved in v1" statements survived in
  `docs/core-extension-abi.md` (the extension→host payload paragraph,
  line ~206, and the `CoreHost` trait list, line ~418) — both rewritten
  to the functional behavior (the core-ext's `pi.set_active_tools`
  wires into the core's active set; the model's tool declarations are
  filtered by it); `docs/bridge-protocol.md:112` verified fine, already
  the WP-1216 "REAL since WP-1216" wording; full-repo grep for
  reserved/no-op/inert near `set_active_tools` clean afterwards (only
  historical task-log lines remain, left as history).
- **L36** (2026-12-01): WP-1216 bug review — 2 MED bugs, both fixed at
  the root cause (this is the FIRST functional fix of the WP — L34/L35
  were port + completeness only):
  (1) **`custom_message` entries dropped from the resume transcript**
  (`src/session.rs`): `entry_message` returned a message only for
  `type == "message"`, so the load-time projection (`project_messages` →
  `load`) silently dropped `custom_message` entries — while
  `append_custom_message` pushes the equivalent message IN MEMORY (the
  stated intent: "participates in the LLM context of later runs").
  Fix: `entry_message` (now `Option<Value>`, owned) reconstructs the
  `role:"custom"` message from a `custom_message` entry (the exact
  field set `append_custom_message` stores: `customType`, `content`,
  `display`, `timestamp` — only when a `content` key is present), so
  resume == live transcript; the projection stays entry-typed
  (message + custom_message only — `custom` STATE entries and
  plan-mode entries are still not messages). Pins:
  `custom_message_projects_into_the_resume_transcript` (append a
  custom message + a plan-mode state entry, close, `load`, assert the
  resumed transcript is field-identical to the live one and the plan
  entry projected nothing) + `entry_message_discrimination_is_exact`
  (5 raw entry shapes, only the two message forms project).
  (2) **the core `active_tools` override is never reset / the
  `get_active_tools` read is a stale load-time snapshot** (real
  triggers: (a) cross-session leak — a plan-mode session's filtered
  set survives into a later session in the same process; (b) fault
  persistence — the extension faulting mid-plan-mode leaves the
  filtered set in flight forever; (c) stale snapshot —
  `pi.getActiveTools` returned the load-time seed, so a mid-session
  `toolsBeforePlanMode` snapshot missed tools added after load, e.g.
  late MCP `direct` tools, or another extension's set). Fix:
  (a/b) `reset_active_tools` (the core's `active_tools` → `None`)
  runs at EVERY core-level `session_start` (fresh start + TUI
  `--resume`), before the extensions' `session_start` handlers — the
  resume path re-scans plan-mode state and re-applies, so an
  in-flight filtered set is never carried over and a faulted
  extension can never wedge a later session; (c) the core-extension
  C ABI moved to **v2** (`PI_EXT_CORE_API_VERSION` 1 → 2, entry
  `pi_ext_core_init_v1` → `pi_ext_core_init_v2`, per the strict
  evolution policy — a vtable slot was added): the new
  `PiCoreApi.get_active_tools` slot lets the host answer with its
  LIVE active set (the core's `CoreExtHost` returns
  `active_tool_names` — the same source `merged_tool_defs` filters
  from); `CoreTransport::get_active_tools` consults it and falls back
  to the local mirror only when a host returns NULL (older hosts /
  simple test hosts); `pi.getActiveTools` now returns the live set.
  The v2 host's `CoreHost` trait gains `get_active_tools` (default
  `None` = no live-set mechanism). All in-tree ports + the raw-ABI
  test stubs + manifests rebuilt to v2 (entry symbol, `abi_version`
  checks, `apiVersion` 2). Pin: `session_start_reset_clears_the_
  previous_sessions_override` (real `CoreExtHost::set_active_tools`
  filters `merged_tool_names` → `reset_active_tools` → the full
  built-in set is back) + plan-mode dlopen-host **cycle 4**
  (`mcp_late_tool` joins the live set after load → the snapshot and
  the restore both include it — the v1 seed could not).
  Docs: `docs/core-extension-abi.md` (version 2, vtable listing +
  payload + sequence + manifest example + the `CoreHost` trait list),
  `docs/core-ext-porting-guide.md` (entry symbol),
  `docs/architecture.md` (entry symbol),
  `docs/stability-contract.md` (0.x breaking record for the v2 ABI),
  the `docs/tests/` matrices (pi-ext-host T-01/T-03, all
  `*-core-host` entry-symbol cells, plan-mode-core-host H-04).
  Gate: workspace `cargo test` 685 (682 baseline + 3 new pins —
  2 session + 1 agent-reset; plan-mode cycle 4 inside the existing
  host test), `cargo fmt` clean, clippy no NEW warnings (the 18
  pre-existing locations unchanged; 12 of them are the same
  `let...else` warnings shifted by the core.rs additions), the
  59+ sidecar e2e net untouched and green (the WP-1003
  `tools_activated` bridge mechanism is a different path — the reset
  only touches the core's `active_tools` override, verified by the
  full suite incl. `tests/mixed_session.rs` and the TUI resume e2e).

- **L37** (2026-12-01): WP-1217 delivered — the authoring scaffolding +
  docs that close E1S5 (and E1). `pi-rust ext new <name>` (a SUBCOMMAND,
  not a cargo template — same pattern as `auth login`; parsed in
  `src/cli.rs` before the option loop, the USAGE line diff-locked to
  `docs/cli-reference.md` by `tests/cli_help.rs`; templates are plain
  strings in `src/ext_new.rs`). **Target choice:** a USER extension
  (ADR 0001) — a separate bridge-v6-speaking process the core spawns —
  NOT a cdylib (the `core-ext/` path is first-party only: release-packed,
  sha256-gated, trusted by definition — ADR 0005/0006, what the porting
  guide covers). The skeleton: `Cargo.toml` (standalone — empty
  `[workspace]` detach, a `pi-ext` PATH dependency, `serde_json`),
  `pi-ext.toml` (the exact keys `src/discovery.rs` accepts:
  `name`/`description`/`bin = "target/release/<name>"`), `src/main.rs`
  (tool `hello` + command `greet` + `on_session_start` +
  `pi_ext::process::run(Ext)`), `tests/harness.rs` (a standalone NDJSON
  harness — 5 tests: the v6 `init` handshake + `ready` catalog, the
  `extension_tool_call` round-trip, the `command` round-trip, the
  fire-and-forget `session_start` + `session_shutdown` exit 0, the v7
  init acceptance), README + .gitignore. **The pi-ext dependency story
  (verified, honest):** `pi-ext` is pre-stable 0.x and NOT on crates.io
  — the scaffold writes a path dependency, resolved in order
  `--pi-ext <path>` → the source tree the running binary was built from
  (`<root>/target/{debug,release}/pi-rust` → `<root>/pi-ext`) → an
  enclosing checkout from the cwd; when that checkout carries a
  `Cargo.lock` it is copied into the scaffold (pinned versions — a fresh
  standalone resolution could pick newer versions and force a cold
  download + compile of the whole tree). The e2e (`tests/ext_new.rs`:
  the real command scaffolds into a temp dir, `cargo build` succeeds,
  `cargo test` in the scaffold is green — asserted as
  `test result: ok. 5 passed`) points `CARGO_TARGET_DIR` at the
  workspace's target dir, so only the scaffold's own units compile —
  `pi-ext` (no features, so the fingerprint matches the workspace's
  unit) + the dependency tree are reused: the e2e runs in ~3 s warm, no
  `#[ignore]`. Docs: `docs/ext-authoring.md` — writing a NEW user
  extension (discovery paths byte-matched to `src/discovery.rs` incl.
  the `--extension-dir` special cases + manifest parser constraints +
  clean-error contract; the trust gate — untrusted project scope inert,
  the TUI prompt's 5 verbatim options, `/trust`, `--approve`/`--no-
  approve`, `trust.json` per-path/nearest-ancestor/`null`-clears,
  `defaultProjectTrust`, the resolution order, the trust-requiring
  resource list; the UI surface — the TUI's advertised
  `["select","confirm","input","editor","notify","custom"]` vs headless
  `[]`, per-method no-UI/timeout/dismiss defaults, the `setWidget`
  documented delta; versioning — pi-ext 0.x policy per the stability
  contract + `protocolVersion` 6/7; standalone running — the scaffold
  harness + a verified runnable one-shot NDJSON pipeline with the exact
  expected output). The doc's shell example was run against the
  scaffolded binary (output matches); the manual example deliberately
  ends on stdin EOF (exit 0) rather than a `session_shutdown` in the
  same burst as unresponded commands — the protocol is turn-based RPC
  (the core always waits for command responses; a shutdown arrives only
  at session end), and a burst-with-shutdown races the in-flight
  command tasks (existing `pi-ext` process-runtime behavior, pinned by
  WP-1205's one-command-at-a-time tests — not a bug to fix here; the
  writer's queued-line drain contract holds). Linked from README
  (§ Rust extensions) + `docs/architecture.md` (the E1 runtime section
  is now "Implemented in full" + a new Authoring bullet). E1S5 → done,
  M12 → delivered (E1 complete: E1S1–E1S5). Gate: fmt clean; clippy —
  no NEW warnings (fixed 2 mine: `needless_question_mark` in the
  dispatch, `doc_lazy_continuation` in the module doc — the scaffold
  doc comment must not start a line with a `+`/digit in rustdoc);
  workspace suite green locally (43 suites, 0 failures). CI run
  46750875714: 7/7 after one macOS rerun — the first macos job was
  cancelled at 15:00 WITHOUT running (GitHub annotation: "The job was
  not acquired by Runner of type hosted even after multiple attempts" —
  macOS arm64 hosted capacity; the rerun took 6m56s green). PR #205
  (stack #192, on top of #204).
- **L38** (2026-12-02): WP-1217 bug review — 6 bugs (1 HIGH, 1 MED,
  4 LOW), all fixed at the root cause (the FIRST functional fix of the
  WP — L37 was delivery):
  (1) **HIGH — clobber of a non-empty dir without a Cargo.toml**
  (`src/ext_new.rs`): the only guard was `Cargo.toml.exists()` — a
  prebuilt Rust extension (pi-ext.toml + bin/, no Cargo.toml —
  legitimate, the core never builds) had its manifest silently
  overwritten (bin → nonexistent target/release/…), a same-named TS
  extension (index.ts) got a pi-ext.toml injected → the Rust manifest
  wins in discovery → the TS extension silently displaced. Fix: refuse
  any NON-EMPTY target dir (up to 3 conflicting entries named in the
  message); empty/absent dir fine; the doc claim is now TRUE
  (ext-authoring.md "existing non-empty directories are refused").
  Pin: e2e `scaffold_refuses_non_empty_dir_without_cargo_toml` — both
  shapes refused, existing files byte-for-byte untouched (no manifest
  / Cargo.toml injected), an empty dir still scaffolded.
  (2) **MED — scaffolded extension dead on windows** (`src/discovery.rs`
  + `src/ext_new.rs`): `bin = "target/release/<name>"` (bare) with no
  `.exe` handling anywhere in the spawn path; cargo on windows emits
  `<name>.exe` → discovery "bin missing — skipped" on a CI-matrix
  platform. Fix at the root layer (a): `resolve_executable` tries the
  bare path, then `bin + ".exe"` when the windows suffix applies
  (gated on `cfg!(windows)` at the single call site) — platform-aware
  regardless of the manifest, fixing ALL Rust extensions (core-exts +
  user peers) on windows, not just the scaffold; the `[bin]`-table
  alternative (b) not needed — (a) alone is complete. Pin:
  `resolves_exe_suffix_and_bare_name` (fabricated dir — platform-
  independent: suffix-only bin resolves with the fallback, stays
  "missing" without it; bare name resolves either way; bare wins when
  both exist). The doc's `[bin]` example was wrong as written
  (`target/aarch64/my-ext` vs cargo's actual
  `target/aarch64-unknown-linux-gnu/release/my-ext`) — fixed, + the
  windows `.exe` note (a single bare `bin` now works same-host on
  every platform).
  (3) **LOW — e2e red under a custom CARGO_TARGET_DIR**
  (`tests/ext_new.rs`): `scaffold()` passed no `--pi-ext`; auto-
  detection needs the binary at `<checkout>/target/{debug,release}/…`
  (parent×3 of current_exe) and the walk-up runs from the tmp cwd
  (never a checkout). Fix: the e2e passes `--pi-ext
  <checkout>/pi-ext` explicitly (`env!("CARGO_MANIFEST_DIR")` — robust
  under any target-dir config); `find_pi_ext` now also derives the
  checkout root (the lock-copy origin) from an explicit path — the
  auto-detect paths already did, so the lock copy kept working.
  (4) **LOW — e2e leaked temp dirs** (`tests/ext_new.rs`, ~96KB/run;
  39 stale had accumulated): a `TempDir` struct with a Drop
  `remove_dir_all` — per-test dirs only, NEVER the shared
  CARGO_TARGET_DIR the scaffold's build reuses.
  (5) **LOW — doc "Expected stdout (in order)" was schedule-
  dependent** (ext-authoring.md): `dispatch_loop` spawns one
  concurrent task per line (WP-1205), so the tool and command
  responses RACE (ids still echo, EOF still exits 0). Reworded: the
  handshake lines are ordered, the two request responses are not —
  correlate by the echoed `id`; a sequential one-request-at-a-time
  pipeline IS ordered.
  (6) **LOW — copied Cargo.lock was v4** (the scaffold copied the
  81KB workspace lock verbatim): cargo < 1.78 hard-errors on a v4
  lock at first scaffold build, and the lock carried ~330
  workspace-member entries irrelevant to the standalone crate.
  Decision: KEEP the pin (reproducible builds + shared-
  CARGO_TARGET_DIR artifact reuse — `cargo generate-lockfile` or
  dropping the copy would re-resolve and could pick newer versions,
  breaking the CI budget claim) but make it correct for the
  standalone crate: the copy is now the lock FILTERED to the scaffold's
  dependency closure (roots pi-ext + serde_json, transitive build
  deps, blocks byte-copied so the pins are exactly the ones the
  checkout compiled) and re-emitted at `version = 3` (readable by
  cargo ≥ 1.63); full-copy fallback when a root is missing from the
  lock (corrupt-lock safety). Pin: the e2e (it builds the scaffold —
  green) + e2e lock assertions (v3 header, keeps pi-ext + serde_json,
  drops pi-rust) + a `filtered_lock` unit test (closure walk,
  single-line deps form, missing root → None).
  Note (pre-existing, not a WP-1217 bug, no code change): the e2e's
  nested cargo build in the SHARED target dir recompiles pi-ext in the
  scaffold's feature context and overwrites the shared pi-ext rmeta
  (identical unit hash both contexts — pi-ext's own features don't
  change, its dependencies' do) — a later recompile of the workspace
  in the same dev target dir can then hit dual-`Value` E0053s until
  `cargo clean -p pi-ext`. CI is unaffected (every job finishes all
  compilation before its test phase); the lock content is irrelevant
  to the mechanism (features come from manifests, not the lock).
  Gate: workspace 691 passed / 0 failed (688 baseline + 3 new pins:
  the refusal e2e, the resolution unit test, the filtered_lock unit
  test); fmt clean; clippy --workspace --all-targets — no NEW warnings
  (pre-existing pi-ext 17 + tests/trust.rs 1 unchanged; 2 of my own
  fixed pre-commit: a doc line starting with `+` = rustdoc list, and a
  needless borrow of the const). CI run 46792646274: 7/7 (macos 7m8s,
  windows 8m52s — the bug-2 platform, ubuntu 4m10s). Stale e2e dirs in
  /tmp: 0 (the reviewer had removed the 39 before this fix; the leak
  itself is closed by the Drop — verified 0 after full runs). PR #205
  (stack #192, on top of #204); PR body updated (lock-copy + refusal
  claims now match the code).

- **L39** (2026-12-02): release-smoke bug fix (v1.4.0, all 3 build jobs
  red) — `find_core_ext_dir` walked cwd BEFORE the executable's dir, so a
  packed release binary run from a checkout of the repo (the release
  smoke's layout) found the repo's `core-ext/` SOURCE dir (no manifest,
  no packed libraries) first and loaded the bundled extensions silently
  not at all (`smoke FAIL: core extension hello not loaded` on
  linux-gnu/darwin/windows; the provider plugins — exe-dir-only
  discovery — loaded fine, which is how the asymmetry was spotted).
  Fix: the exe dir is walked first (the packed binary finds its own
  `core-ext/` regardless of cwd); the dev-tree source hit still loads
  nothing as before (the e2e stages via `PI_RUST_CORE_EXT_DIR`, which
  wins over both walks). Regression e2e `packed_dir_wins_over_the_cwd_source_shadow`
  (tests/core_ext.rs): the release layout (copied binary next to a
  packed `core-ext/`) run from a cwd carrying a source `core-ext/`
  shadow, no override — asserts the load line. Docs re-synced
  (core-extension-abi.md steps + override bullet, architecture.md
  discovery line). Local note: `bridge::tests::n_peer_sidecar_plus_two_fake_peers_kill_one`
  fails locally on a CLEAN main too (the sidecar imports the vendored
  `upstream/packages/coding-agent/dist/index.js`, gitignored + built by
  the CI's upstream step — an environment artifact, not a regression;
  green on CI).

- **L40** (2026-12-02): release-smoke bug fix #2 (v1.4.0, all 3 build jobs
  red AGAIN after the discovery fix landed) — the packed manifest
  hardcoded `"apiVersion": 1`, but the core's ABI gate is v2 (`PI_EXT_CORE_API_VERSION = 2`,
  pi-ext/src/core.rs) — every library was refused (`manifest apiVersion 1
  != 2 — refused`; the discovery fix from L39 made the packed dir
  reachable first, which exposed this next stale literal). The literal
  drifted when the ABI was bumped v1→v2 during M12 (the e2e's
  `packed_ext(…, api: 2)` stayed honest, the release shell didn't). Fix:
  the workflow reads the version from the source constant at packaging
  time (FATAL if the grep misses) — the manifest can no longer drift from
  the host gate. The tag had to be re-cut twice in total (v1.4.0 → the
  #208 discovery fix, → this workflow fix; no release object existed, so
  the immutable-assets regime was untouched).
