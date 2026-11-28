# Core-extension C ABI (v1)

The contract between a **core extension** (a Rust cdylib,
[ADR 0006](adr/0006-core-extensions-load-in-process-as-so.md)) and the host
that `dlopen`s it. Implemented by `pi_ext::core` (the cdylib side) and —
target state, WP-1210 — by the core's loader (the host side). The
reference implementation of the host side is the test host
[`examples/pi-ext-core-example/tests/host.rs`](../examples/pi-ext-core-example/tests/host.rs).

The in-process transport replaces the bridge's stdio with function
pointers; **nothing else changes** — payloads are the same JSON wire types
(`pi-ext/src/wire`, WP-1202), registration identity is the name, and the
shared `Extension` API (WP-1203/1204) is bound to this transport exactly
as it is bound to the stdio v6 transport (WP-1205, `pi-ext/src/dispatch`).

## Entry

```c
// exported by every core-extension cdylib
int pi_ext_core_init_v1(const PiCoreApi* api);
```

- **Returns `1`** on success, **`0`** on failure (NULL `api`, ABI version
  mismatch, or a panicking `init` — all logged, none fatal to the host).
- **`PI_EXT_CORE_API_VERSION = 1`** (`pi_ext::core::PI_EXT_CORE_API_VERSION`).
  The extension checks `api->abi_version` before doing anything; a mismatch
  is a **clean init failure**, never a crash. Bump the constant and the
  entry suffix (`pi_ext_core_init_v2`) together — the ABI is
  append-only: new vtable slots are added at the end, the host fills its
  own struct, and older extensions ignore the extras.

## The `PiCoreApi` vtable

```c
struct PiCoreApi {
  uint32_t abi_version;             // must be PI_EXT_CORE_API_VERSION
  void*    user_data;               // opaque host pointer, passed back to every callback
  // host → extension (installed by the extension via install_callbacks)
  void  (*install_callbacks)(const PiCoreExtCallbacks*);
  // extension → host (implemented by the host)
  void  (*register_tool)(const char* descriptor_json);
  void  (*on)(const char* event);
  void  (*register_command)(const char* descriptor_json);
  void  (*register_shortcut)(const char* descriptor_json);
  void  (*register_flag)(const char* descriptor_json);
  const char* (*get_flag)(const char* name);
  const char* (*ui_request)(const char* request_json);
  void  (*send_user_message)(const char* text_json);
  void  (*append_entry)(const char* entry_json);
  void  (*set_active_tools)(const char* tools_json);
  void  (*execute_tool)(const char* request_json);
  void  (*forward_mcp_server)(const char* server_json);
  const char* (*pane_open)(const char* request_json);
  void  (*pane_update)(const char* pane_id, const char* pane_json);
  void  (*pane_close)(const char* pane_id);
};
```

Extension→host calls happen **during `init`** (registrations, `get_flag`,
`ui.*` dialogs from init-time handler code) and later from any thread.
`user_data` is opaque: the host typically sets it to the per-extension
state, and the extension's callbacks receive it as their first argument.

## The `PiCoreExtCallbacks` table

```c
struct PiCoreExtCallbacks {
  void* user_data;                 // = PiCoreApi.user_data (the extension keeps its state behind it)
  const char* (*on_event)(const char* name, const char* payload_json);
  const char* (*invoke_tool)(const char* tool_name, const char* input_json);
  const char* (*invoke_command)(const char* name, const char* args);
  const char* (*invoke_shortcut)(const char* key);
  const char* (*provider_stream_open)(const char* request_json);
  const char* (*provider_stream_next)(const char* stream_id);
  void  (*provider_stream_close)(const char* stream_id);
  void  (*on_pane_key)(const char* pane_id, const char* key);
  void  (*shutdown)(void);
};
```

One table per cdylib (one extension); the host keeps a `user_data` →
extension map and calls one extension at a time (decision fan-out is
serial, like the sidecar).

### Payload shapes (JSON, the wire types)

| call | payload | return |
|---|---|---|
| `on_event` | `name`: event name (`tool_call`, `message_update`, …); `payload_json`: the wire event (minus `id`) | **NULL** (fire-and-forget) or **`result_json`** (the wire decision type, e.g. `{"block":true,"reason":…}`) |
| `invoke_tool` | `tool_name`; `input_json` (the tool input) | `{"result":…}` or `{"error":…}` (wire `ExtensionToolResult`) |
| `invoke_command` | `name`; `args`: the raw argument string | `null`, a bare value, or `{"error":…}` (the command's return) |
| `invoke_shortcut` | `key`: the resolved key | NULL (handled) or `{"error":…}` (unknown key) |
| `provider_stream_open` | the wire `provider_stream` request (minus `id`): `{streamId?, model:{provider,id,api?,name?}, messages[], options}` | `{"streamId":…}` (ack) or `{"error":…}` |
| `provider_stream_next` | `stream_id` | the next wire `AssistantMessageEvent` JSON, or **NULL** once the stream ended (the extension emits a terminal `Done`/`Error` event before returning NULL) |
| `provider_stream_close` | `stream_id` | — (frees the stream state; idempotent) |
| `on_pane_key` | `pane_id`; `key` | — (the pane's `onKey`) |
| `shutdown` | — | — (calls the extension's `session_shutdown`; must never panic) |

Extension→host payloads are the wire types too: `register_tool` /
`register_command` / `register_shortcut` / `register_flag` take the
descriptor JSON (the `ready` catalog shapes, minus the core-added
`shortcutDiagnostics`); `ui_request` takes the wire `ui_request` request
(the `action` + `actionId` + params) and returns the wire
`extension_ui_response` JSON; `execute_tool` takes `{id?, tool, input}`
and returns NULL (the result arrives via the `on_event` `tool_result`);
`forward_mcp_server` takes the wire `McpServerConfig`.

### String ownership (both directions)

- **Host → extension** (parameters): valid for the duration of the call;
  the extension copies what it needs.
- **Extension → host** (returns): valid **until the next callback on the
  same thread** (a per-thread buffer); the host copies before the next
  call. Same convention as the provider-plugin ABI.
- NUL-terminated UTF-8; JSON payloads never carry raw NULs.

### The error convention

Any fallible return that is not NULL/`null` may be `{"error": "…"}`.
`provider_stream_next` returns NULL (not an error object) for
"stream ended"; stream-level failures surface as a terminal
`Error` event **before** the NULL.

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

## Init sequence & lifecycle

1. Host `dlopen`s the library, `dlsym`s `pi_ext_core_init_v1`.
2. Host fills `PiCoreApi` (abi_version = 1, `user_data` = per-extension
   state, vtable function pointers).
3. `pi_ext_core_init_v1(api)`:
   - checks `abi_version` (mismatch → log + return 0),
   - builds the core state (`&'static` vtable reference, `user_data`, a
     private single-thread tokio runtime) and registers it under
     `user_data`,
   - calls the extension's `init(pi)` (the shared API bound to the
     vtable transport — init-time `pi.*` calls already cross the vtable),
   - `install_callbacks` (the `PiCoreExtCallbacks` table),
   - logs `core extension ready: N tools, M commands, K providers`.
4. The session runs: host → `on_event` / `invoke_*` / `provider_stream_*`
   / `on_pane_key`; extension → `register_*` (late registration is
   allowed), `ui_request`, `execute_tool`, …
5. `shutdown()` — the host's final call; the extension's
   `session_shutdown` handlers run (panics caught → logged, never
   propagated). State teardown on `dlclose` is best-effort.

**Init is one-shot**: a second `init` on the same `user_data` fails
cleanly (the host never re-inits an already-loaded cdylib; the test host
re-inits with a *fresh* `user_data`).

## Threading

- The extension's handler code runs on the calling host thread inside the
  trampoline; blocking work runs on the extension's private tokio runtime
  (`block_on`). One extension at a time (host serializes).
- The extension→host vtable calls are synchronous and must be
  re-entrant-safe on the host (they may happen while the host is inside a
  callback of the *same* extension).

## Example

The complete reference pair — an example cdylib
([`examples/pi-ext-core-example/src/lib.rs`](../examples/pi-ext-core-example/src/lib.rs):
tools, commands, event decision, UI dialog + custom pane, flag, shortcut,
provider, MCP forward, panicking command) and the test host that
`dlopen`s it
([`tests/host.rs`](../examples/pi-ext-core-example/tests/host.rs): init,
ready catalog, init-time vtable calls, tool/command round-trips, event
decisions, provider streams, the fault boundary, shutdown + re-init,
version mismatch) — is the CI dlopen gate
(`cargo test -p pi-ext-core-example`, Linux; the cdylib must at minimum
compile on all three targets).
