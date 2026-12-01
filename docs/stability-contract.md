# pi-rust v1 stability contract

What pi-rust v1.0 freezes. This contract covers the surfaces users and
integrations rely on; anything not listed here is internal and may
change without notice, and the deprecation policy at the bottom governs
how frozen surfaces may evolve.

## CLI surface

`docs/cli-reference.md` is the source of truth — it is the exact output
of `pi-rust --help`, diff-tested by `tests/cli_help.rs` on every run.
Frozen:

- **Flags**: every option in the reference — one-shot
  (`--scenario`/`--prompt`/`--template`, `--image`), provider/model
  (`--provider`, `--model`), session (`--session-file`, `--resume`,
  `--fork`, `--list-sessions`), output (`-p`/`--print`,
  `--mode text|json|rpc`, `--print-usage`), trust (`--approve`/`-a`,
  `--no-approve`/`-na`), and misc (`--extension-dir`, `--agent-dir`,
  `--isolated`, `--command`, `--bench`, `--version`, `-h`/`--help`).
- **Subcommands**: `auth login <provider>` (account or `--api-key`;
  `--no-browser` prints URLs).
- **Exit codes**: `0` clean · `1` fatal (startup/config) · `2`
  model-script or shutdown failure · `3` degraded (sidecar crashed
  mid-run; built-ins kept working).
- **`--version` output format**: `pi-rust <major.minor.patch>` (e.g.
  `pi-rust 1.0.0`).
- **Env**: `PI_CODING_AGENT_DIR` (agent dir, upstream name), `PI_RUST_SIDECAR` (sidecar entry override), `PI_RUST_NODE` (node binary).

## Bridge protocol

`docs/bridge-protocol.md` is the source of truth: protocol version
**6**, NDJSON over stdio between the Rust core (client) and the Node
sidecar (server). The protocol is **versioned and additive-only**:

- The `init` handshake carries `protocolVersion`; the sidecar rejects a
  non-current version with an init error response and exits non-zero.
- Evolution is additive: new optional fields, commands or events are
  allowed (versions 1–6 only added — e.g. `mcpConfig` in v2,
  `keybindings` in v4, `projectTrusted` in v6); existing wire shapes
  are never removed or renamed.
- Unknown or unsubscribed event names are logged and ignored, never
  fatal, in both directions.
- A protocol **bump** (protocolVersion +1) is required for any breaking
  change.

## Extension API (`pi-ext`)

The `pi-ext` crate's `pi` module — the `pi` object + `ctx` mirror of the
upstream extension API ([ADR 0002](adr/0002-mirror-full-upstream-extension-api.md)) — is
**pre-stable: 0.x policy** until the extension API is declared stable
(ADR 0003):

- **0.x semver**: breaking changes to the `pi` API surface are allowed in
  **minor** crate releases and carry a migration note in that version's
  release notes; non-breaking additions ship any time. The crate's
  version number tracks the repo release for convenience — the
  stability *level* is 0.x, so the v1 freeze above does not apply to it.
- **0.x migration notes** (the record): WP-1206 (the core target) —
  `pi_ext::pi::ProviderStreamFn` is now `Arc<dyn …>` instead of
  `Box<dyn …>` (the core target shares the provider's `streamSimple`
  closure with a spawned stream task, so it must be cloneable). Passing
  a closure to `Provider::new` is unaffected (the boxing is internal);
  code that explicitly constructs a `ProviderConfig` / `ProviderStreamFn`
  value must wrap the fn in `Arc::new(…)` instead of `Box::new(…)`, and
  the fn is now `Clone`. Breaking under the 0.x minor-breaks policy
  (the stability *level* is 0.x, even though the crate number tracks
  the repo release). WP-1216 — every `Extension` event handler
  (`on_session_start`, `on_agent_end`, …) now takes `&Pi` as its first
  parameter, and every `Command`/`Shortcut` handler closure takes `&Pi`
  as its last (upstream's factory-captured `pi`: the original's handlers
  call `pi.*` actions through the closure they were registered in —
  plan-mode's toggle/agent_end do). The `pi` object is the runtime
  handle the transport wires, so a handler may now call any `pi` action
  (send_message, set_active_tools, …) directly instead of routing
  through captured state. Migration: add the `&Pi` parameter to the
  handler signature and use it for the captured-API calls (the earlier
  ports needed only the parameter added; plan-mode uses it). Breaking
  under the 0.x minor-breaks policy (the stability *level* is 0.x, even
  though the crate number tracks the repo release). WP-1216 bug fix —
  the core-extension C ABI moved to **v2** (`PI_EXT_CORE_API_VERSION`
  1 → 2, entry symbol `pi_ext_core_init_v1` → `pi_ext_core_init_v2`):
  the `PiCoreApi` vtable gains the `get_active_tools` slot, so
  `pi.getActiveTools` reads the host's LIVE active set (the v1
  load-time `activeTools` seed could not see tools added after load,
  e.g. late MCP `direct` tools, or another extension's set — a
  mid-session snapshot like plan-mode's `toolsBeforePlanMode` was
  stale). Per the ABI's strict evolution policy the slot addition
  required the version + entry-suffix bump together; all in-tree ports
  were rebuilt for v2. Migration: rebuild the cdylib against the
  updated `pi-ext` (the entry symbol + `PiCoreApi` literal change is
  the only source edit; the `activeTools` seed is still sent — it is
  now the port mirror's fallback when a host returns NULL).
  Breaking under the 0.x minor-breaks policy (the stability *level* is
  0.x, even though the crate number tracks the repo release).
- **The mirror is the contract**: the surface is the 1:1 wire-expressible
  mirror of the upstream `pi` + `ctx` API. The catalog ↔ API parity test
  (`pi-ext/tests/parity.rs` against `pi-ext/tests/fixtures/v6-catalog.jsonl`)
  enforces the ADR 0002 parity rule on every run: no capability exists
  in the framework that the bridge v6 catalog cannot express, and no v6
  catalog capability is missing from the framework.
- **Wire types**: `pi_ext::wire` is pinned to bridge protocol v6 —
  additive-only, same rules as the Bridge protocol section above.
- A **stable extension API** is a deliberate milestone decision (E1S2),
  not a version-number change; only after it do the v1-freeze and
  deprecation-policy sections of this contract apply to `pi-ext`.

## Session file format

The **upstream JSONL v3 format** (README § Sessions): one JSON object
per line — a header line, then an entry tree where each entry carries
`id`/`parentId`; entry types include `message`, `session_info`,
`custom`, `thinking_level_change`, `model_change` (plus `compaction`
entries from auto-compaction). pi-rust session files open in pi and pi
session files load in pi-rust — proven by a test that feeds a
pi-rust-written file to the original upstream `SessionManager`. Default
location: `<agentDir>/sessions/<encoded-cwd>/<ISO>_<id>.jsonl` (upstream layout).

## `~/.pi` layout (agent dir)

The agent dir resolves like upstream `getAgentDir`: `--agent-dir` > env
`PI_CODING_AGENT_DIR` > `~/.pi/agent` (README § "Agent dir, `~/.pi` and
extension discovery"). Default contents:

- `settings.json` — core settings (defaults, incl. `defaultProjectTrust`)
- `auth.json` — stored credentials (format below)
- `sessions/` — session files (format above)
- `prompts/` — prompt templates
- `extensions/` — user-scope extension dir (stage 2 of the upstream
  three-stage discovery; project `.pi/extensions` is stage 1, `--extension-dir` stage 3)
- `skills/` — always-scanned skill directory
- `mcp.json` — agent-dir MCP servers (upstream shape)
- `keybindings.json`, `themes/` — TUI user bindings and custom themes
- `trust.json` — per-path project-trust decisions
  (`{ "<canonical-path>": true | false | null }`, nearest-ancestor
  lookup)
- `tui-stderr.log` — TUI-mode sidecar/core diagnostics (not config)

pi-rust creates the agent dir `0700` when it does not exist (a pre-existing dir keeps its mode).

## auth.json format

A JSON object keyed by provider name. An `api_key` entry is
`{ "<provider>": { "type": "api_key", "key": "<literal> | ${ENV_VAR}" } }`
(README § Credentials). Resolution is stored-first: a stored credential
beats the ambient env var (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, …);
neither present → typed error naming the env var. Key material never
appears in logs or error text. Credentials stored by
`pi-rust auth login` (oauth kinds) are consumed sidecar-side: token
refresh and rotated write-back run in the sidecar, no token crosses the
wire.

## Deprecation policy

- **Breaking changes** to a frozen surface ship in a **MAJOR** version
  and carry a migration note in that version's release notes.
- **Non-breaking additions** (new optional flags, wire fields, entry
  types) are backward compatible.
- **Deprecation**: a CLI flag or wire/file field is announced as
  deprecated at least **one minor version** before it may be removed;
  deprecated items keep working until the removal version.
