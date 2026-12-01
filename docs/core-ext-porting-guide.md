# Porting guide: TS extensions → `core-ext/` core extensions

**Status:** the E1S4 closing document (WP-1216, ADR 0005) — every bridge-matrix
example extension is now a Rust cdylib loaded in-process by the core
(`dlopen` + manifest gate, no Node process). This guide is the recipe for
porting any upstream TS extension to a `core-ext/` crate: the API mapping
table, the general recipe, the per-port notes (all six ports), and the
documented deltas.

The ABI contract itself (vtable, entry symbol, string ownership) is
[`docs/core-extension-abi.md`](./core-extension-abi.md); the port decisions
are [ADR 0005](./adr/0005-bridge-matrix-ports-as-core-extensions.md) and
[ADR 0006](./adr/0006-core-extensions-load-in-process-as-so.md).

## The six ports

| Port | Upstream | Shape | Reference for |
| --- | --- | --- | --- |
| [`core-ext/hello`](../core-ext/hello/src/lib.rs) | `examples/extensions/hello.ts` | one tool, in-process execution | the cdylib skeleton, the ABI entry, the `Tool` registration |
| [`core-ext/permission-gate`](../core-ext/permission-gate/src/lib.rs) | `examples/extensions/permission-gate.ts` | `tool_call` decision + `ui.select` dialog | the blocking-decision + dialog pattern (headless default vs TUI dialog) |
| [`core-ext/claude-rules`](../core-ext/claude-rules/src/lib.rs) | `examples/extensions/claude-rules.ts` | file I/O on `session_start` + prompt section on `before_agent_start` | the session-state pattern (write on start, read later) |
| [`core-ext/prompt-customizer`](../core-ext/prompt-customizer/src/lib.rs) | `examples/extensions/prompt-customizer.ts` | `systemPromptOptions.sections` set/delete | the prompt-section patch (the in-place mutation → returned patch) |
| [`core-ext/with-deps`](../core-ext/with-deps/src/lib.rs) | `examples/extensions/with-deps/` (own npm deps) | one tool backed by an external dependency | the npm-dependency → Rust-crate mapping |
| [`core-ext/plan-mode`](../core-ext/plan-mode/src/lib.rs) | `examples/extensions/plan-mode/` (598 lines) | **the full surface**: flag, commands, shortcut, tool decisions, context filtering, `before_agent_start` injection, `turn_end`/`agent_end` tracking, `getActiveTools`/`setActiveTools`, `appendEntry` + resume-restore, `sendMessage`/`sendUserMessage`, `select`/`editor`/`setStatus`/`setWidget` UI | the deep-API reference port |

## API mapping (upstream → `pi-ext`)

### Registration (upstream `pi.register*`)

| Upstream | `pi-ext` (core target) | Notes |
| --- | --- | --- |
| `pi.registerTool(name, {description, parameters, execute})` | `pi.register_tool(Tool::new(name, desc, schema::object(&[...], &req), handler).with_label(…))` | `parameters` (JSON Schema) maps to `pi_ext::pi::schema` builders; `execute`'s `{content, details, isError, terminate}` → `AgentToolResult`. |
| `pi.registerCommand(name, {description, handler})` | `pi.register_command(Command::new(name, handler).with_description(…))` | The handler closure receives `(args, &ExtensionContext, &Pi)` and returns a future — the Rust analog of upstream's `(args, ctx) => …` with the factory-captured `pi` available. |
| `pi.registerShortcut(key, {description, handler})` | `pi.register_shortcut(Shortcut::new("ctrl+alt+p", handler).with_description(…))` | Key ids are lowercase strings (`Key.ctrlAlt("p")` → `"ctrl+alt+p"`). |
| `pi.registerFlag(name, {description, type, default})` | `pi.register_flag(Flag::new(name, FlagKind::Boolean).with_description(…).with_default(json!(…)))` | The CLI flag value crosses as `get_flag` (the core's permissive `--name[=value]` collection — upstream `unknownFlags`; the cli passes unknown flags through instead of rejecting them). |
| `pi.registerProvider(...)` / `pi.registerMcpServer(...)` | `pi.register_provider(...)` / `pi.register_mcp_server(...)` | MCP registration is hosted by the core (D13) — the vtable answer is NULL. |

### Events (upstream `pi.on(event, handler)`)

Declare the events you handle in the `Extension` impl's `events()` (the
host sends only subscribed events):

| Upstream event | `Extension` method | Returns |
| --- | --- | --- |
| `tool_call` (decision) | `on_tool_call` | `Option<ToolCallEventResult>` (`{block, reason, terminate}` — the upstream `{block: true, reason}` shape) |
| `before_agent_start` (decision) | `on_before_agent_start` | `Option<BeforeAgentStartResult>` (`{messages, system_prompt, sections}`) |
| `context` / `context_with_system` (decision) | `on_context` / `on_context_with_system` | `Option<Vec<AgentMessage>>` — the filtered conversation, used as-is |
| `tool_result` (decision) | `on_tool_result` | `Option<ToolResultEventResult>` |
| `input` (decision) | `on_input` | `Option<InputEventResult>` (`continue`/`transform`/`handled`) |
| `user_bash`, `session_before_compact` | `on_user_bash`, `on_session_before_compact` | the respective result types |
| `session_start`, `agent_start`, `agent_end`, `turn_start`, `turn_end`, `message_*`, `set_model`, `set_thinking_level`, `session_shutdown`, `mcp_servers_change`, … | the `on_*` fire-and-forget methods | nothing |

Two event-shape notes:

- The pi-rust core's **live** context event is `context_with_system` (the
  full conversation including the system message; a `context`-only
  subscription still works — the dispatch strips the system message and
  restores it after the filter). Ports that upstream wires on
  `"context"` subscribe to `context_with_system` here.
- `before_agent_start` arrives with `messageType: "user"` (raw `prompt`)
  or `messageType: "custom"` (`message` — a run triggered by an extension
  `sendMessage` with `triggerTurn`). Upstream handlers that gate on
  `messageType === "user"` port unchanged (plan-mode's injection skips
  the custom-triggered execute run).

### Actions (upstream `pi.*` methods)

| Upstream | `pi-ext` | Notes |
| --- | --- | --- |
| `pi.getActiveTools()` | `pi.get_active_tools()` | Seeded from the core's built-ins + MCP `direct` tools at load; the port shadows it with its own `setActiveTools` calls. |
| `pi.setActiveTools(names)` | `pi.set_active_tools(&names)` | **Real in the core** (WP-1216): the core filters the model's tool declarations by the set (`merged_tool_defs`); unknown names stay in the set and are dropped from the declarations. |
| `pi.sendUserMessage(content, opts)` | `pi.send_user_message(content, opts)` | `opts.deliver_as`/`expand_prompt_templates`. |
| `pi.sendMessage({customType, content, display}, {deliverAs, triggerTurn})` | `pi.send_message(MessageContent::Text(…), SendUserMessageOptions { custom_type, display, trigger_turn, deliver_as, … })` | A `custom_type` message persists as a `custom_message` entry (it joins later runs' LLM context; `display: true` streams the card). `trigger_turn` additionally enqueues the custom-triggered run (`before_agent_start` carries `messageType: "custom"`). `deliver_as: "nextTurn"` = persist now, no run (the message rides the next user prompt's context). |
| `pi.appendEntry(customType, data)` | `pi.append_entry(custom_type, data)` | The core fills id/parentId/timestamp and persists a `custom` entry. |
| `pi.setSessionName` / `pi.getSessionName` / `pi.setLabel` | the same-named methods | |
| `pi.getFlag(name)` | `pi.get_flag(name)` | Resolves from the CLI (upstream `unknownFlags` semantics: `--name=value`, `--name value`, bare `--name` = `true`; last occurrence wins, the scan stops at `--`); falls back to the registered default. |
| `pi.setModel` / `pi.setThinkingLevel` | `pi.set_model` / `pi.set_thinking_level` | |

### Context (upstream `ExtensionContext`)

| Upstream | `pi-ext` | Notes |
| --- | --- | --- |
| `ctx.mode` / `ctx.hasUI` | `ctx.mode` / `ctx.has_ui` | `has_ui` is `false` headless — dialog-gated code paths early-return (the plan-mode `agent_end` plan branch does exactly the original's `!ctx.hasUI` check). |
| `ctx.cwd` | `ctx.cwd` | The core's cwd (the project dir for scan-driven extensions). |
| `ctx.sessionManager.getEntries()` | `SessionStartEvent.entries` | The core fills the `session_start` event with the session's persisted entries (the resume-restore seam — plan-mode's scan). |
| `ctx.ui.select/confirm/input/editor` | `ctx.ui.select/confirm/input/editor` | Blocking dialogs (the core blocks the calling thread on the TUI answer, the sidecar's same seam); `None`/`false` on dismiss/timeout/no-UI. |
| `ctx.ui.notify(msg, kind?)` | `ctx.ui.notify(msg, Option<NotifyKind>)` | F&F; headless records a `ui_default` line. |
| `ctx.ui.setStatus(key, text\|undefined)` | `ctx.ui.set_status(key, Option<&str>)` | The TUI footer (keyed status). |
| `ctx.ui.setWidget(key, lines\|undefined)` | `ctx.ui.set_widget(key, Option<&[String]>)` | **Documented delta**: the pi-rust TUI has no widget area — the request lands in the TUI event log (the sidecar's default arm: recorded, not rendered); the status footer carries the progress instead. |
| `ctx.ui.setTitle` / `ctx.ui.setEditorText` | `ctx.ui.set_title` / `ctx.ui.set_editor_text` | |
| `ctx.ui.theme.fg(color, text)` / `theme.strikethrough` | **identity** | **Documented delta**: no theme channels over the ABI — the TUI renders status/widget text plain. Keep the strings byte-identical otherwise. |

## The recipe (any TS extension → `core-ext/`)

1. **Read the original line by line; build the feature inventory.** Every
   `pi.register*`, `pi.on`, `pi.*` call, every `ctx.*` read is a mapping
   row. Note the observable surface (tool outputs byte-for-byte, block
   reasons, dialog prompts, persisted entry shapes) — that is what the
   parity tests assert.
2. **Scaffold the crate** (copy `core-ext/hello`): `[lib] crate-type =
   ["cdylib", "rlib"]`, `pi-ext` (path) + `serde_json` in
   `[dependencies]`, `libloading` in `[dev-dependencies]`; the ABI entry:
   `#[no_mangle] pub unsafe extern "C" fn pi_ext_core_init_v2(api) -> i32 {
   pi_ext::core::init(api, MyExt) }`. Add the crate to the workspace
   `members`, the `release.yml` `for p in …` loops + manifest (ADR 0006),
   and a `tests/host.rs` (the dlopen host).
3. **Map the state.** Upstream's factory closure scope (`let x = …;
   pi.on(…)` capturing `x`) becomes extension struct state
   (`Arc<Mutex<…>>`): event handlers take `&self`; command/shortcut
   handlers get only `(args, ctx, pi)` — capture the `Arc` in `init`.
4. **Map the events** through the `Extension` impl + `events()`
   (subscription list = your `pi.on` names, with the `context` →
   `context_with_system` note).
5. **Map the dialogs.** Upstream `await ctx.ui.select(…)` inside a
   handler → the same call; in fire-and-forget handlers (synchronous
   trait methods) wrap it in the port's `block_on` helper (the core's UI
   round-trip is a synchronous vtable call — the future completes on the
   first poll; no runtime needed). Keep the headless gate
   (`ctx.has_ui`) before the dialog.
6. **Copy the strings byte-for-byte** (block reasons, dialog titles,
   option lists, notify texts, injected prompt text, card content).
7. **Map the dependencies** (the `with-deps` pattern): each npm dep → a
   Rust crate (latest stable; std-first — `regex` for regex lists,
   `humantime` for durations, …) declared in the crate's own
   `Cargo.toml` (the workspace root stays untouched); verify the
   byte-exact outputs against the original's (the A/B baseline is the
   unmodified TS original through the sidecar in
   `tests/extension_bridge.rs`).
8. **Write the tests, three layers:**
   - unit tests (pure logic: pattern lists, parsers — the original's
     vitest matrix ports 1:1);
   - `tests/host.rs` (the dlopen host: init → drive the vtable events →
     scripted `ui_request` answers → assert the `register_*` payloads,
     decision results, `set_active_tools`/`append_entry`/`send_user_message`
     payloads);
   - real-core e2e in `tests/core_ext.rs` (`packed_<port>` + `run_packed`
     with the scenario fake model — asserts the session transcript +
     the `[core]` diagnostics).
9. **Prove the A/B baseline**: the unmodified original's scenario through
   the sidecar (`tests/extension_bridge.rs`) stays untouched and green —
   the port matches it scenario-for-scenario.
10. **Ship it**: add the crate to `release.yml` (the six-crate loop +
    manifest + the smoke's load-line assert), build the release payload
    locally, commit with the attribution footer.

## Hard parts (annotated)

### plan-mode: the resume-restore scan

The original's `session_start` handler reads
`ctx.sessionManager.getEntries()` (the full persisted history) and does
three things the port had to reproduce exactly:

- restore the **last** `plan-mode` custom entry (`enabled`/`todos`/
  `executing`/`toolsBeforePlanMode` — the `??` fallback chain);
- when resuming an **executing** plan, re-scan only the messages **after
  the last `plan-mode-execute` entry** for `[DONE:n]` markers (a stale
  `[DONE:n]` from a previous plan before the marker must not count);
- re-apply `enablePlanModeTools` when the restored state is enabled.

The seam: the pi-rust core fills `SessionStartEvent.entries` from the
session file at the fan-out. Entry shapes differ slightly from the
upstream TS (custom messages persist as `custom_message` entries with an
entry-level `customType` instead of a `message` entry) — the scan keys on
the entry-level `customType`, which both shapes carry.

### plan-mode: `setActiveTools` made real

Upstream's `setActiveTools` mutates the live tool set; the pi-rust core
kept the slot a documented no-op until WP-1216. The wiring: the vtable
`set_active_tools` lands in `CoreExtHost` (the `[core]` log line), writes
the `Core`'s `active_tools` set, and `merged_tool_defs` (built fresh per
run/per turn) filters the model's tool declarations by it. `getActiveTools`
reads the same set (seeded at load from the built-ins + MCP `direct`
tools). The plan-mode tool arithmetic (the snapshot-restore
`getPlanModeTools`/`getNormalModeTools` dedup-in-order) is pure logic in
the port, tested against the original's lists.

### plan-mode: `sendMessage` with `triggerTurn`

The execute path sends two custom messages (the todo card `followUp`,
the execute marker `triggerTurn + followUp`), the second of which runs
the agent. The core enqueues a custom-triggered run (`QueuedUser
{ custom_trigger }`): no user message, no `input` decision, and the run's
`before_agent_start` carries `messageType: "custom"` + the message — so
upstream handlers that gate on `messageType === "user"` (plan-mode's
injection) skip it, exactly as the original intends.

### with-deps: the npm → Rust dependency mapping

The only port with an external dependency: npm `ms` → Rust `humantime`.
The mapping rule: pick the crate whose output matches the original
byte-for-byte for the acceptance inputs; where the semantics differ, the
port implements the **original's** semantics (the A/B baseline is the
judge, not the crate's docs). The dependency lives in the crate's own
`Cargo.toml` — the workspace root manifest is untouched (ADR 0006's
payload rule: every crate in the release `core-ext/` dir builds from its
own manifest).

### context filtering: the stored-vs-wire tool-call shape

The core persists assistant tool calls in the compact form
(`{type:"toolCall", id, name, input}`); the wire type
(`pi_ext::wire::ContentBlock::ToolCall`) speaks the upstream form
(`arguments`). The `context` handlers see the **stored** conversation, so
the wire type accepts both (`arguments` with an `input` alias), and the
core normalizes a handler-returned conversation back to the stored form
before the provider call (a filtered conversation re-serializes the wire
shape).

## Documented deltas (all ports)

- **theme**: `ctx.ui.theme.fg`/`strikethrough` → identity (no theme
  channels over the ABI; plain text in the TUI).
- **setWidget**: recorded in the TUI event log, not rendered (no widget
  area); the status footer carries the progress.
- **context event**: `context_with_system` is the live event (the
  `context` handler still works via the dispatch's strip/restore).
- **before_agent_start injections are run-scoped**: upstream keeps the
  injected custom message in the in-memory conversation across runs of a
  session; the pi-rust core builds each run's injected messages fresh
  (they were never persisted upstream either). The context filter ports
  unchanged (it also guards user messages that literally carry the
  marker).
- **`deliverAs: "followUp"`** is satisfied by immediate persistence
  (all plan-mode callers send at `agent_end`, when the run is already
  done — the transcript order is identical to the original's queued
  delivery).
- **CLI flags**: the core cli is permissive for unknown `--name[=value]`
  flags (upstream `unknownFlags` parity) — a misspelled core flag is
  collected as an extension flag rather than rejected (the upstream
  behavior is the same).

## Test matrix

- `tests/extension_bridge.rs` — the A/B baseline (the unmodified TS
  originals through the sidecar) — untouched by the ports.
- `tests/core_ext.rs` — the real-core e2e per port (`hello_e2e_*`,
  `permission_gate_*`, `claude_rules_*`, `prompt_customizer_*`,
  `with_deps_*`, `plan_mode_*`).
- `core-ext/<port>/tests/host.rs` — the dlopen host per port.
- `core-ext/<port>/src/*.rs` `#[cfg(test)]` — the original's vitest
  matrices (1:1 for plan-mode: `plan-mode-utils.test.ts` + the flow
  asserts of `plan-mode-extension.test.ts`).
