# Core-extension C ABI (v1)

The contract between a **core extension** (a Rust cdylib,
[ADR 0006](adr/0006-core-extensions-load-in-process-as-so.md)) and the host
that `dlopen`s it. Implemented by `pi_ext::core` (the cdylib side) and the
host-side loader `pi_ext::host` (the `CoreExtRegistry` the core drives —
[the host side](#the-host-side-the-cores-loader), WP-1210); the core's own
wiring against the real `Core` is `CoreExtHost` (`src/coreext.rs`). The
test host
[`examples/pi-ext-core-example/tests/host.rs`](../examples/pi-ext-core-example/tests/host.rs)
stays the reference for the cdylib-side contract (the CI dlopen gate).

The in-process transport replaces the bridge's stdio with function
pointers; **nothing else changes** — payloads are the same JSON wire types
(`pi-ext/src/wire`, WP-1202), registration identity is the name, and the
shared `Extension` API (WP-1203/1204) is bound to this transport exactly
as it is bound to the stdio v6 transport (WP-1205, `pi-ext/src/dispatch`).

## Entry

```c
// exported by every core-extension cdylib
int pi_ext_core_init_v2(const PiCoreApi* api);
```

- **Returns `0` on success, non-zero on failure** (NULL `api`, ABI version
  mismatch, an already-initialized library, or a panicking `init` — all
  logged, none fatal to the host; the host must skip the extension and
  discard anything registered during the failed init).
- **`PI_EXT_CORE_API_VERSION = 2`** (`pi_ext::core::PI_EXT_CORE_API_VERSION`).
  The extension checks `api->abi_version` before doing anything; a mismatch
  is a **clean init failure** (log + non-zero return), never a crash.
  **Evolution policy (v1, unchanged in v2)**: the version check is **strict**
  — there is no append-only compatibility promise. Any change to a struct (a
  field added, removed or moved — even at the end) requires a version bump
  (bump `PI_EXT_CORE_API_VERSION` and the entry suffix `pi_ext_core_init_vN`
  together); a v2 extension refuses a host with any other `abi_version`, and
  a v2 host must only load extensions whose entry it was built for. A host
  that wants to support several versions probes the entry symbols by version
  suffix, highest first. **v2** (WP-1216 bug fix): added the
  `get_active_tools` slot — `pi.getActiveTools` reads the host's LIVE active
  set (the v1 load-time `activeTools` seed could not see tools added after
  load, e.g. late MCP `direct` tools, or another extension's set).

## The `PiCoreApi` vtable

> **Generated from the `#[repr(C)]` definition in
> [`pi-ext/src/core.rs`](../pi-ext/src/core.rs)** — field names, types and
> order are the ABI. Keep this listing in sync with the struct;
> `pi-ext/tests/abi_doc.rs` pins the field names and order, and the dlopen
> test host is the live layout check (it builds the struct by value
> against the real cdylib).

```c
struct PiCoreApi {
  uint32_t    abi_version;              // must be PI_EXT_CORE_API_VERSION
  const char* initial_ctx;              // host context-seed JSON, or NULL (below)
  // host-implemented; every call carries the extension's user_data first
  void        (*register_tool)(void* user_data, const char* tool_json);
  void        (*on)(void* user_data, const char* event_name);
  void        (*register_command)(void* user_data, const char* command_json);
  void        (*register_shortcut)(void* user_data, const char* shortcut_json);
  void        (*register_flag)(void* user_data, const char* flag_json);
  void        (*register_provider)(void* user_data, const char* provider_json);
  const char* (*register_mcp_server)(void* user_data, const char* name, const char* config_json);
  void        (*install_callbacks)(void* user_data, const PiCoreExtCallbacks* cbs);
  const char* (*get_flag)(void* user_data, const char* name);
  const char* (*ui_request)(void* user_data, const char* request_json);
  void        (*send_user_message)(void* user_data, const char* message_json);
  void        (*append_entry)(void* user_data, const char* custom_type, const char* data_json);
  void        (*set_session_name)(void* user_data, const char* name);
  int32_t     (*set_model)(void* user_data, const char* model_json);
  void        (*set_thinking_level)(void* user_data, const char* level);
  const char* (*execute_tool)(void* user_data, const char* request_json);
  const char* (*exec)(void* user_data, const char* request_json);
  void        (*set_active_tools)(void* user_data, const char* tools_json);
  void        (*pane_update)(void* user_data, const char* pane_id, const char* pane_json);
  void        (*pane_close)(void* user_data, const char* pane_id);
  const char* (*get_active_tools)(void* user_data);
};
```

The payload per field (the code's doc comments, verbatim):

- `abi_version` — the host's ABI version (checked against
  `PI_EXT_CORE_API_VERSION`).
- `initial_ctx` — the host's initial context seed (JSON: `{ mode, hasUi?,
  cwd?, sessionName?, model?, thinkingLevel?, paneTimeoutMs?, activeTools?,
  logFile? }`) or NULL
  (defaults: the host process's cwd, headless, the 30 s pane timeout);
  a malformed payload → logged defaults. `paneTimeoutMs` is the pane's
  capability timeout override (ms) — the core target's counterpart of the
  stdio handshake's negotiated `timeoutMs` (see Custom panes).
  `logFile` (in-process hosts — the Rust core in TUI mode) routes the
  init-phase diagnostics (the `ready` report, a rejected load-time MCP
  forward) to that file instead of raw stderr, which would leak onto the
  terminal before the TUI takes the screen (usability audit 2026-12-03,
  P2-8); absent or unopenable → stderr.
- `register_tool` — `ready.tools` entry JSON.
- `on` — subscribe to a v6 event name (fire-and-forget or decision); the
  host only sends subscribed events.
- `register_command` — `{ name, description? }`.
- `register_shortcut` — `{ key, description? }`.
- `register_flag` — `ready.flags` entry JSON (minus `extensionPath`).
- `register_provider` — `ready.providers` entry JSON
  (`{ name, models: [{ provider, id, api?, name? }] }`).
- `register_mcp_server` — name + `McpServerConfig` JSON; NULL = hosted,
  non-NULL = the host's typed error string (logged, never an init
  failure).
- `install_callbacks` — installs the host→extension callback table (once,
  during init).
- `get_flag` — the host's CLI value for `--<name>` (JSON) or NULL (no
  occurrence); the extension applies the kind coercion + the registered
  default.
- `ui_request` — the wire `ui_request` request; a dialog method
  (`select`/`confirm`/`input`/`editor`) → the `extension_ui_response`
  JSON, a fire-and-forget method → NULL.
- `send_user_message` — `{ text, images? }`.
- `append_entry` — customType + data JSON (the core is the source of
  truth and persists it).
- `set_session_name` — the new name.
- `set_model` — `ModelRef` JSON; 1 = switched, 0 = not (e.g. no auth for
  the provider).
- `set_thinking_level` — the level.
- `execute_tool` — `{ toolCallId, toolName, input }` → the
  `AgentToolResult` JSON or `{"error": …}`.
- `exec` — `{ command, args }` → the `ExecResult` JSON (`{ stdout,
  stderr, code, killed, truncated }`).
- `set_active_tools` — a JSON array of names. The host REPLACES the
  active tool set with it (WP-1216: functional — the core filters the
  model's tool declarations by the names, unknown names match nothing;
  the seed is the core's full set at load — built-ins + MCP `direct`
  tools + the extensions' model-visible tools). The slot is kept for
  ABI stability (the v1 layout is frozen); a host without an
  active-set mechanism may no-op it.
- `pane_update` — pane id + `PaneDescriptor` JSON. The pane opens on the
  component's **first host call** — `update` *or* `next_key` (sidecar
  order: `pane_open` after a successful factory, before the first update;
  a factory that fails before that opens nothing). The core vtable has no
  `pane_open` slot: the extension signals the open with the first
  `pane_update` (an empty descriptor carrying the `custom`-negotiated
  `blocked` when `next_key` was the first call), and the host opens lazily
  on the first update (it tracks that). The open/close/end semantics live
  in the shared dispatch core (`pi-ext/src/dispatch::PaneState`) — one for
  both transports (the stdio target's open signal is the `pane_open`
  line).
- `pane_close` — pane id (the component called `done`; the result
  resolves extension-side and does not cross).
- `get_active_tools` — a JSON array of names: the host's LIVE active tool
  set (the core's `merged_tool_defs` universe — built-ins + MCP `direct`
  tools + the extensions' model-visible tools — minus any
  `set_active_tools` override in flight). v2 (WP-1216 bug fix): the v1
  load-time `activeTools` seed was the extension's view and could not see
  tools added after load (late MCP `direct` tools) or another extension's
  set; a mid-session snapshot (e.g. plan-mode's `toolsBeforePlanMode`) now
  captures the true current set. NULL = the host has no live-set mechanism
  (the extension keeps its local mirror — the v1 behavior).

Extension→host calls happen **during `init`** (the `ready` snapshot,
`get_flag`, `ui.*` dialogs from init-time handler code) and later from any
thread.

`user_data` is **extension-owned**: the extension creates its state at
init and passes the pointer in `install_callbacks`; the host stores it,
echoes it back as the first argument of every callback, and never
allocates, frees or mutates it. A callback invoked with a pointer the
extension did not install (a stale pointer after `shutdown`) no-ops.

## The `PiCoreExtCallbacks` table

> **Generated from the `#[repr(C)]` definition in
> [`pi-ext/src/core.rs`](../pi-ext/src/core.rs)** — keep in sync
> (`pi-ext/tests/abi_doc.rs` pins the field names and order).

```c
struct PiCoreExtCallbacks {
  // host→extension (installed by the extension during init; the host must
  // not call any of these after shutdown)
  const char* (*on_event)(void* user_data, const char* name, const char* payload_json);
  const char* (*invoke_tool)(void* user_data, const char* tool_name, const char* input_json);
  const char* (*invoke_command)(void* user_data, const char* name, const char* args);
  const char* (*invoke_shortcut)(void* user_data, const char* key);
  const char* (*provider_stream_open)(void* user_data, const char* request_json);
  const char* (*provider_stream_next)(void* user_data, const char* stream_id);
  const char* (*provider_stream_close)(void* user_data, const char* stream_id);
  void        (*on_pane_key)(void* user_data, const char* pane_id, const char* key_json);
  void        (*shutdown)(void* user_data);
};
```

One table per cdylib (one extension per library); the host stores the
table (copied from the cdylib's static) and the `user_data` pointer, and
calls one extension at a time (decision fan-out is serial, like the
sidecar).

### Payload shapes (JSON, the wire types)

| call | payload | return |
|---|---|---|
| `on_event` | `name`: event name (`tool_call`, `message_update`, …); `payload_json`: the v6 command JSON minus `id` (`{"event": <wire event>}`) | **NULL** (the extension did not subscribe, or a fire-and-forget event) or, for a subscribed decision event, the **`data`** JSON: the handler's result per the bridge decision shapes (docs/bridge-protocol.md) — `null`/`{}` when the handler changes nothing (protocol default). E.g. `tool_call` → `{"result": <ToolCallEventResult> or null, "input": …}` — `input` is always echoed back unchanged (the Rust handler cannot mutate it) |
| `invoke_tool` | `tool_name`; `input_json` (the tool input) | the wire `AgentToolResult` JSON (`{ content, details?, structuredContent?, usage?, isError?, terminate? }`) or `{"error":…}` (unknown tool) |
| `invoke_command` | `name`; `args`: the raw argument string | the handler's result JSON (`null` when it returned `None`) or `{"error":…}` (unknown name) |
| `invoke_shortcut` | `key`: the resolved key (dispatch is case-insensitive) | NULL (handled) or `{"error":…}` (no shortcut owns the key) |
| `provider_stream_open` | `{ streamId?, model:{provider,id,api?,name?}, messages[], options }` (the wire `provider_stream` request) | `{"streamId":…}` (ack; an absent `streamId` is assigned by the extension) or `{"error":…}` (unknown provider / no such model) |
| `provider_stream_next` | `stream_id` | the next wire `AssistantMessageEvent` JSON, blocking per event; **NULL** once the stream ended (the extension emits a terminal `Done`/`Error` event before returning NULL), for an unknown `stream_id`, or a faulted extension |
| `provider_stream_close` | `stream_id` | — (frees the stream state; idempotent) |
| `on_pane_key` | `pane_id`; `key_json`: the wire `PaneKeyInput` JSON (`{ code, text? }`) | — (the pane's `onKey`; the host must pump pane keys from a thread other than the one blocked in the trampoline that opened the pane — the TUI event loop) |
| `shutdown` | — (the `user_data` pointer only) | — (idempotent; frees the extension state and drops its runtime; the host must not call any callback afterwards). **Does not run the extension's `session_shutdown` handlers** — those run only if the host sends a `session_shutdown` event via `on_event` (the extension subscribed; fire-and-forget), which it must do *before* calling `shutdown` to get them |

Extension→host payloads are the wire types too: `register_tool` /
`register_command` / `register_shortcut` / `register_flag` /
`register_provider` take the descriptor JSON (the `ready` catalog shapes,
minus the core-added `shortcutDiagnostics`); `register_mcp_server` takes
the server name + the wire `McpServerConfig`; `ui_request` takes the wire
`ui_request` request (the `method` tag + id + params) and returns the
wire `extension_ui_response` JSON (dialog methods) or NULL (fire-and-forget
methods); `execute_tool` takes `{ toolCallId, toolName, input }` and
**returns** the wire `AgentToolResult` JSON or `{"error": …}` — the result
flows through the return value, not through an event (the `tool_result`
decision event is a separate subscription); `exec` takes `{ command, args }`
and returns the wire `ExecResult` JSON; `send_user_message` takes
`{ text, images? }`; `append_entry` takes the customType + data (the core
is the source of truth and persists it); `set_session_name` /
`set_thinking_level` take the value; `set_model` takes the `ModelRef` JSON
(1 = switched, 0 = not); the `set_active_tools` slot takes a JSON
array of names (functional since WP-1216 — the extension's
`pi.set_active_tools` wires into the core's active set and the model's
tool declarations are filtered by it — see above);
`pane_update` takes the pane id + `PaneDescriptor` JSON (the pane opens on
the component's first host call — `update` or `next_key`; the first
`pane_update` is the open signal the host tracks — see Custom panes);
`pane_close` takes the pane id (the component called `done`; the result
resolves extension-side and does not cross).

### String ownership (both directions)

- **Host → extension** (parameters *and* returns): valid for the duration
  of the call; the extension copies what it needs.
- **Extension → host** (returns): valid **until the next callback on the
  same thread** (a per-thread buffer); the host copies before the next
  call. Same convention as the provider-plugin ABI.
- NUL-terminated UTF-8; JSON payloads never carry raw NULs.

### The error convention

Any fallible return that is not NULL/`null` may be `{"error": "…"}`.
`provider_stream_next` returns NULL (not an error object) for
"stream ended"; stream-level failures surface as a terminal
`Error` event **before** the NULL.

## Custom panes (v6)

`ui.custom` drives the host's pane surface: `pane_update` (descriptor
out), `pane_close` (close out), `on_pane_key` (key in). The pane
lifecycle is the shared dispatch-core semantics
(`pi-ext/src/dispatch::PaneState`) — **one for both transports** (the
stdio target and this one cannot drift):

- **Lazy open**: the pane opens on the component's **first host call** —
  `update` *or* `next_key` (sidecar order: `pane_open` after a successful
  factory, before the first update; a factory that fails before that opens
  nothing). The core vtable has no `pane_open` slot — the open is the first
  `pane_update` (an empty descriptor carrying the `custom`-negotiated
  `blocked` when `next_key` was the first call); the host opens lazily on
  the first update and tracks that. So a `next_key` before any `update`
  opens the pane (the stdio target behaves the same — it emits
  `pane_open`).
- **End**: `done(result)` resolves the extension-side promise — the result
  does not cross. The pane is closed **exactly once**, and only if it
  opened (the host closes only panes it opened).
- **Capability timeout**: a hung component must not wedge the host — the
  host thread blocked in the trampoline cannot time the pane out, so the
  **extension** enforces the pane's capability timeout (the stdio target's
  negotiated `timeoutMs`; the core target's counterpart — default
  `30_000` ms, overridable in the `initial_ctx` seed's `paneTimeoutMs`):
  on timeout the pane resolves to the upstream default (`None`) and an
  opened pane is closed. (Dialogs are the opposite: the host blocks in the
  `ui_request` call, so the host enforces their timeout.)

## Fault boundary (ADR 0006)

Every core→extension call is wrapped in `catch_unwind` on **both** sides:

- **Extension side (the reliable half).** The trampolines are plain
  `C`-ABI and never unwind: each wraps its dispatch in `catch_unwind`
  *inside the cdylib*, where the panic is native to that runtime. Why not
  let the raw panic cross into the host? The host and the cdylib are
  separate Rust runtime instances — a panic unwinding across the DSO
  boundary is a **foreign exception** the host's `catch_unwind` cannot
  catch (it would abort). A caught panic **marks the extension
  faulted** (a flag in the extension state + an `extension_error` log
  line) and the call returns the error
  `{"error": "extension faulted: <panic message>"}`. A faulted extension
  **refuses every further call** with the same error; `shutdown` still
  works.
- **Host side (the backstop).** The host wraps every call in
  `catch_unwind` (the ADR safety net) and treats any error whose message
  starts with the marker **`extension faulted`**
  (`pi_ext::core::FAULT_MARKER`) as a fault: it marks the extension
  faulted in its own state and **skips it for the rest of the session**
  (no further calls), logging once. Memory faults (segfaults) are not
  catchable — accepted per ADR 0006 (first-party code, CI-gated).

The extension also guards its provider *streams*: a panicking stream
producer task surfaces as a typed terminal `Error` event (the
provider-plugin pattern), never a silent dead stream.

**Panic attribution**: the trampoline's `catch_unwind` carries the panic
payload — there is deliberately **no process-global panic hook** on the
core target (the cdylib shares the host's process; a global "last panic"
slot could carry a non-extension panic into the fault report — the stdio
target's hook is safe, the extension *is* its own process). The one
exception: a panicking *pane factory task* surfaces with a generic
message — a tokio `JoinError` carries no payload (the task boundary
swallows it).

## Init sequence & lifecycle

1. Host `dlopen`s the library, `dlsym`s `pi_ext_core_init_v2`.
2. Host fills `PiCoreApi` (`abi_version` = 2, `initial_ctx` = the
   context-seed JSON or NULL, the vtable function pointers). The host
   keeps the `PiCoreApi` STRUCT valid for the extension's whole
   lifetime — the extension stores a `&'static` reference into it
   (it must NOT be a `load`-stack local: the first post-init vtable
   call would read freed stack — the WP-1213 segfault). The
   `initial_ctx` POINTER itself need only stay valid for the init
   call (the seed is copied during init).
3. `pi_ext_core_init_v2(api)`:
   - checks `api != NULL` (NULL → log + return 1),
   - checks `abi_version` (mismatch → log + return 1),
   - checks one-shot (a second init on an already-initialized library →
     log + return 1),
   - builds the extension state (the `'static` vtable reference, the
     context from `initial_ctx`, a private multi-thread tokio runtime) —
     from here on the state pointer is the `user_data`,
   - calls the extension's `init(pi)` (the shared API bound to the
     vtable transport — init-time `pi.*` calls already cross the vtable
     with the `user_data` pointer; a panicking `init` is caught → clean
     failure, the state is not installed),
   - registers the `ready` snapshot with the host in registration order:
     `register_tool` (per tool), `on` (per subscribed event),
     `register_command`, `register_shortcut`, `register_flag`,
     `register_provider`, then the load-time MCP forwards
     (`register_mcp_server` — a rejected forward is logged, never an
     init failure),
   - `install_callbacks` (the `PiCoreExtCallbacks` table, with the
     `user_data` pointer),
   - logs `core extension ready: N tools, M commands, K providers
     (events: …)` and returns 0.
4. The session runs: host → `on_event` / `invoke_*` / `provider_stream_*`
   / `on_pane_key`; extension → vtable calls (late registration is
   allowed, `ui_request`, `execute_tool`, …).
5. `session_shutdown` (optional, host-triggered): the host sends a
   `session_shutdown` event via `on_event` — **that** is what runs the
   extension's `session_shutdown` handlers (only if the extension
   subscribed; fire-and-forget). A panicking handler trips the fault
   boundary (logged; the extension is marked faulted and refuses further
   calls) — `shutdown` still works.
6. `shutdown` — the host's final call (best-effort, idempotent): swaps
   the state out of the per-library registry, drops the runtime and the
   state, releases the one-shot flag. It only tears down state — it does
   **not** run the `session_shutdown` handlers (step 5). After it, the
   `user_data` pointer is dead (callbacks no-op). State teardown on
   `dlclose` is best-effort.

**Init is one-shot per library**: a second `init` on an
already-initialized library fails cleanly (a per-library flag — the host
never re-inits a loaded cdylib). After `shutdown`, a re-init on the same
library works (the flag is released; a fresh state with a fresh
`user_data` pointer — the test host exercises shutdown → re-init).

## The host side (the core's loader)

The host side of the ABI is `pi-ext::host` — the `dlopen` host the core
drives (one FFI boundary owner, WP-1210): the `CoreExtRegistry` (the
loader + the in-core registry) and the `CoreHost` trait (the vtable
targets the host implements). The core wires it in `src/coreext.rs`
(`CoreExtHost` — the vtable targets against the real `Core`: the load-time
MCP forward, TUI dialogs, user messages, session entries/name, model/
thinking switching, nested tool execution, `pi.exec`, panes) and installs
the loaded registry into the `BridgeRuntime` (`set_core`) **after config
+ trust resolution and BEFORE the first session event** (the `CoreExtHost`
needs the `Arc<Core>`, so the runtime starts on a placeholder registry
that no extension is ever loaded from).

### The real-core loading sequence

1. **Dir discovery** — `find_core_ext_dir(cwd)` (`src/coreext.rs`, the
   `find_sidecar` pattern): the `PI_RUST_CORE_EXT_DIR` override (must be
   an existing dir), then a `core-ext/` subdirectory found within six
   levels **upward from the executable's dir**, then the same walk from
   `cwd`. The exe dir is FIRST: a packed binary must find its own
   bundled `core-ext/` regardless of cwd — a cwd-upward hit on the
   repo's `core-ext/` SOURCE dir (run from a checkout, the release
   smoke's layout) would shadow the packed dir and load nothing
   (v1.4.0 release smoke, 2026-12-02). `None` = no core-ext dir at
   all — no core extensions. A dev-tree hit (the repo's `core-ext/`
   source dirs carry no `libpi-ext-*` libraries) loads nothing (the dev
   mode; the e2e stages via the override).
2. **Manifest gate** — every library in the dir is loaded only through
   the dir's `manifest.json` ([shape below](#the-packed-install-layout)).
   A missing or unparseable manifest refuses **every** library (without
   a manifest nothing is verifiable); the manifest is deserialized
   strictly (all keys required, unknown fields rejected — a generated
   manifest that drifted from this shape makes the load fail loud, the
   `documented_manifest_shape_parses_and_rejects_drift` test pins it).
3. **Per library, in NAME order** (the packed file names
   `libpi-ext-<name>.<ext>`): the entry must exist in the manifest,
   `apiVersion` must equal `PI_EXT_CORE_API_VERSION` (2), and the file's
   sha256 must match the manifest (case-insensitive). Each failure is a
   **refusal** of that library (logged; the others continue) — never a
   silent load. Then `dlopen` + the entry-point `init` above.
4. **Faults** — an `init` failure is a skip (anything registered during
   the failed init is discarded); a panicking library trips the
   [fault boundary](#fault-boundary-adr-0006) and is skipped for the rest
   of the session. The session continues in every case.

`CoreExtRegistry` reads (what the core and the TUI-facing surfaces use):
`extensions()`, the registered-state aggregations `commands()` /
`shortcuts()` (name order, FAULTED-skip, first source wins a name
collision), `flags()` / `ext_models()` (first source wins a collision),
`active_tools()` (the activation-rule filter — cross-source name
collisions are resolved by the bridge's `model_tools()`), the owner
lookups
`command_owner` / `shortcut_owner` / `tool_owner` / `model_owner`
(non-faulted, architecture order), the dispatch entry points
`decision` / `fire` / `fire_forget` / `invoke_command` /
`invoke_shortcut` / `invoke_tool` / `stream_open` / `stream_next` /
`stream_close`, the pane routing (`pane_owner`, `has_pane`), `shutdown`
(every extension, name order), `host()`.

The `CoreHost` trait is the host's half of the vtable (the extension→host
calls land here through the trampolines): `register_mcp_server`,
`ui_request` (dialog methods block on the TUI answer or the headless
default; the fire-and-forget `notify` lands in the event log in BOTH
modes with the sidecar's shape per mode — TUI: the transcript line
`kind: "notify"` (rendered `ℹ <message>`), headless: the generic no-UI
request line `kind: "extension_ui_request"` + `response: null` (the
`ui_default` parity — one headless NDJSON shape for "an extension UI
request with no UI to answer", TS or core extension)),
`ui_response`, `send_user_message`, `append_entry`,
`set_session_name`, `set_model`, `set_thinking_level`, `execute_tool`,
`exec`, `set_active_tools` (the core's `CoreExtHost` replaces the
active set — the model's tool declarations are filtered by it),
`get_active_tools` (the core's `CoreExtHost` returns the LIVE active set
— the `merged_tool_defs` names, minus any override in flight — so a
mid-session snapshot captures tools added after load; default `None`
= no live-set mechanism, the port keeps its mirror),
`pane_update`, `pane_close`, `get_flag` (default `None` —
no CLI flag surface exists yet, so the core returns "no occurrence"),
and `log` (the host's diagnostic seam — the fault mark, the collision
and init-unwind lines route through it instead of raw stderr; default
`eprintln!` for non-TUI hosts, the core's `CoreExtHost` overrides it to
the core's log sink: stderr headless, log file in TUI mode — a raw
stderr write mid-session would corrupt the TUI frame).
The threading contract: a target runs on the **calling** thread (a tokio
worker for tool/command/stream paths, the TUI thread for pane keys);
targets that need the async core spawn a task on the captured runtime
handle and block the calling thread on the answer.

The core's `initial_ctx` seed (the context the extension gets at init —
the core target has no handshake, so the seed is the only load-time
context): `{ mode, hasUi, cwd, model, thinkingLevel, activeTools,
logFile? }` — `logFile` is the TUI log file (`<agentDir>/tui-stderr.log`)
in TUI mode, absent headless (P2-8).

### The packed install layout

Relative to the binary (like `sidecar/`), one directory, one packed
library per core extension:

```
<install>/core-ext/libpi-ext-hello.so            # .so / .dylib / .dll
<install>/core-ext/libpi-ext-permission-gate.so  # WP-1212 (one per core extension)
<install>/core-ext/manifest.json
```

`manifest.json` (the strict shape the loader verifies — name,
`apiVersion`, sha256 **per library**):

```json
{
  "extensions": [
    { "name": "hello", "apiVersion": 2, "sha256": "<sha256 hex of the packed library>" },
    { "name": "permission-gate", "apiVersion": 2, "sha256": "<sha256 hex of the packed library>" }
  ]
}
```

- The packed library name is `libpi-ext-<name>.{so,dylib,dll}` — the
  `lib` prefix on **every** platform, including Windows (the cargo
  cdylib `hello.dll` is renamed into the convention when the release
  stages it).
- The sha256 is of the **packed** file (computed after staging).
- The release payload (`.github/workflows/release.yml`): builds each
  core-extension crate per **non-musl** target, stages
  `core-ext/libpi-ext-<name>.<ext>` + the generated `manifest.json` into
  the artifact; the release smoke run asserts the
  `core extension <name> loaded` startup line. musl artifacts ship
  **without** `core-ext/` (the D18 constraint — a missing dir is the
  normal no-core-extension state); `install.sh`'s whole-tree copy
  unpacks it next to the binary.
- `PI_RUST_CORE_EXT_DIR` overrides the dir (mirrors `PI_RUST_SIDECAR`).
  A set-but-broken value (missing path or not a directory) logs ONE
  diagnostic (`PI_RUST_CORE_EXT_DIR=… is not a directory — no core
  extensions loaded`) and the normal discovery (the executable's dir
  upward, then cwd) still proceeds — it never silently yields an empty
  registry.

### Decision order & the TUI surface

The loaded registry is the architecture order's **FIRST slot**:
**core extensions (registry name order) → sidecar (peer #0) → user Rust
peers (discovery scan order)** — across every surface the `BridgeRuntime`
merges: the model tool set, decision events (the first `block` wins,
results combine in order), fire-and-forget fan-out (core extensions
first), the routed requests (`command` / `shortcut` /
`extension_tool_call` / `provider_stream` — a core extension runs
**in-process**, a peer over the bridge), provider models, and flags. A
name collision: the **earlier** source wins, the later one is dropped +
logged once (the tool-collision rule's direction).

A faulted core extension contributes nothing anywhere: owner lookups
(`command_owner`/`shortcut_owner`/`tool_owner`/`model_owner`) skip it, so
its commands, shortcuts, tools and providers are neither listed nor
dispatchable for the rest of the session (ADR 0006).

The **TUI consumers** see core-ext registrations through the same path
as a peer's: the slash menu's extension commands and the shortcut
keybinding loop are fed from the runtime's architecture-order
aggregations (`BridgeRuntime::commands()` / `shortcuts()` — core
extensions first, then the peers), the model picker's extra models are
the runtime's `ext_models()` aggregation merged AFTER the registry is
installed (`set_core` — the core-ext's registered provider models
appear in the picker), and dispatch of both goes through
`BridgeRuntime::request` (core-first, in-process). Core panes render on
the TUI's pane surface (`pane_open`/`pane_update`/`pane_close` — the core
vtable has no `pane_open` slot; the first `pane_update` is the open
signal the host synthesizes the `pane_open` from); core-ext dialogs use
the TUI's
dialog surface (headless: the upstream no-UI default).

### The Rust-only sidecar-skip rule

The sidecar (Node) is spawned **unless** the run is Rust-only
(`src/cli.rs`): when **NO TS extension is discovered** (project / agent /
`--extension-dir`) **but Rust-native work is present** — a discovered
Rust user peer **or** a `core-ext/` dir holding at least one packed
`libpi-ext-*.so|dylib|dll` library — the sidecar is not started at all
(no Node process). Consequences: the sidecar's js/ts built-in
extensions are unavailable on a Rust-only run — `tool_search` is the
exception since E5S15 (the core hosts it natively — `src/tool_search.rs`,
declared while searchable MCP tools exist; the sidecar's built-in
hosting was removed), `llama` since E5S16 (the core hosts the
llama.cpp provider natively — `src/provider/llama.rs`; the sidecar's
built-in hosting was removed), and `codemode` since E5S17 (the core
hosts it natively — `src/codemode/`, an embedded QuickJS sandbox via
`rquickjs`; the sidecar's built-in hosting was removed — the sidecar
now loads user js/ts extensions only, ADR 0007 / D22) — and the
`BridgeClient` for the sidecar slot is dead — the existing "sidecar
unavailable" protocol path (no `ready`, decisions resolve to protocol
defaults).

What STILL forces a Node spawn:

- **any discovered TS extension** (any of the three scopes), or
- **a run without Rust-native work** — no TS extension AND no Rust user
  peer AND no packed `core-ext/` libraries (a plain run, or the dev
  tree, whose `core-ext/` source dirs carry no packed libraries). The
  sidecar's js/ts built-ins (codemode) keep working until their
  own core-native stories (tool_search is core-native since E5S15,
  llama since E5S16).

The pre-scan is **file-based** (`has_packed_libraries` — a directory
listing, no load): a source tree that only *has* `core-ext/` crates
never triggers the skip; only packed libraries do.

## Threading

- The extension's handler code runs on the calling host thread inside the
  trampoline; blocking work runs on the extension's private tokio runtime
  (multi-thread; the trampolines `block_on` it). One extension at a time
  (host serializes).
- The extension→host vtable calls are synchronous and must be
  re-entrant-safe on the host (they may happen while the host is inside a
  callback of the *same* extension).

## Example

The complete reference pair — an example cdylib
([`examples/pi-ext-core-example/src/lib.rs`](../examples/pi-ext-core-example/src/lib.rs):
tools, commands, event decision, UI dialog + `ui.custom` pane (first host
call `next_key` before any `update`; a `hang` mode), flag, shortcut,
provider, MCP forward, panicking command) and the test host that
`dlopen`s it
([`tests/host.rs`](../examples/pi-ext-core-example/tests/host.rs): init,
ready catalog, init-time vtable calls, tool/command round-trips, the
`ui.custom` pane (open on the first host call, the host-pumped key,
`done` → `pane_close`; the hung component at the seed's `paneTimeoutMs`
→ default + close), event decisions, provider streams, the fault
boundary, shutdown + re-init, version mismatch) — is the CI dlopen gate
(`cargo test -p pi-ext-core-example`, Linux; the cdylib must at minimum
compile on all three targets).
The first production port of the shape is the minimal reference cdylib
[`core-ext/hello`](../core-ext/hello/) (WP-1209, [ADR 0005](adr/0005-bridge-matrix-ports-as-core-extensions.md)) — the upstream `hello.ts` as one stateless tool (its dlopen host, `core-ext/hello/tests/host.rs`, pins the field-for-field parity with the TS original).
