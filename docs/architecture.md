# Architecture — pi-rust

pi-rust is a Rust port of earendil-works/pi. Deployables: the **`pi-rust`
binary** (agent loop, model runtime, built-in tools, session storage, TUI), the
**Node sidecar** (runs the original, unmodified upstream TypeScript extension
loader/runner), and — target state, E1S2–E1S5 — **core extensions** (Rust
`.so`/`.dll`/`.dylib`, in-process) and **user Rust extensions** (Rust
subprocesses). Decisions are recorded in [`adr/`](./adr/); the plan lives in
[`epics.md`](./epics.md).

## Topology

```mermaid
flowchart LR
  subgraph core["pi-rust core (Rust)"]
    agent["agent loop · tools · session · trust"]
    rt["extension runtime"]
  end
  subgraph cext["core extensions — in-process .so (ADR 0006, target)"]
    ce["hello · permission-gate · claude-rules · prompt-customizer · with-deps · plan-mode"]
  end
  subgraph sidecar["Node sidecar (unchanged)"]
    loader["upstream loader + runner"]
    ts["TS user extensions"]
  end
  subgraph peers["user Rust extensions — one subprocess each (ADR 0001, target)"]
    ru["ext A · ext B · …"]
  end
  agent --> rt
  rt -- "C ABI vtable, JSON payloads" --> ce
  rt -- "bridge NDJSON (v6 today, v7 target)" --> loader
  loader --> ts
  rt -- "bridge NDJSON (per peer)" --> ru
```

- **Core (Rust):** agent loop and model runtime ([src/agent.rs](https://github.com/ripmav/pi-rust/blob/main/src/agent.rs)),
  built-in tools ([src/tools.rs](https://github.com/ripmav/pi-rust/blob/main/src/tools.rs)),
  sessions ([src/session.rs](https://github.com/ripmav/pi-rust/blob/main/src/session.rs)),
  trust ([src/trust.rs](https://github.com/ripmav/pi-rust/blob/main/src/trust.rs)), TUI ([src/tui/](https://github.com/ripmav/pi-rust/tree/main/src/tui)).
  Loads `<agentDir>/models.json` natively (E3S1, JSONC) and serves its
  OpenAI-compatible providers through the built-in driver — a Node-free run.
  **No shell execution from config files (D12, answered by the PO
  2026-11-24):** models.json `apiKey` supports literals and
  `$ENV_VAR`/`${ENV_VAR}` templates (unset var = typed error naming the var,
  never its value); `!command` is a typed rejection — the same rule the core
  already applies to `auth.json` credentials.
  The core never streams models of *extension*-registered providers itself.
  Hosts **all** MCP servers itself — the configured ones (agent-dir
  `mcp.json` + trusted project `.pi/mcp.json`, E3S3, [src/mcp.rs](https://github.com/ripmav/pi-rust/blob/main/src/mcp.rs):
  JSON-RPC over stdio + streamable HTTP, upstream naming/schemas/exposure,
  native tool execution) — the core is the **single source of truth for
  MCP (D13, answered by the PO 2026-11-24)**: from E3S5 the sidecar hosts
  no MCP servers at all (its built-in mcp extension + `mcpConfig` path are
  removed); until E3S5 the `oauth`/`auth` config servers stayed
  sidecar-side as the documented interim — since E3S5 the core skips
  them with a logged warning (no host remains; D17). Extension
  `pi.registerMcpServer` registrations are forwarded to the core over the
  bridge (`mcp_server_register`, additive in protocol v6 — E3S5 follow-up)
  and hosted by the core exactly like configured servers (same transports,
  naming, exposure, native execution); a failed forward is a typed
  extension-side error, and the core's `mcp_servers_change` forward carries
  the full set (configured + extension-registered). Owns the oauth builtin
  it streams compiled-in (`kimi-coding`, E3S4,
  [src/oauth.rs](https://github.com/ripmav/pi-rust/blob/main/src/oauth.rs))
  and, since E4S2 (M15), the other four oauth builtins (radius,
  github-copilot, xai, meta) as **provider plugins** — auto-loaded cdylibs
  (ABI v1, `docs/provider-plugin-abi.md`) from `<exe dir>/providers/`
  (bundled) + `<agentDir>/providers/` (user): the core drives their
  device-flow logins, refreshes (ABI refresh request) and streams.
  `kimi-coding` stays compiled-in (E4S3 descoped by the PO).
- **Sidecar (Node):** spawned next to the binary
  ([`find_sidecar`](https://github.com/ripmav/pi-rust/blob/main/src/cli.rs),
  override `PI_RUST_SIDECAR`); runs the unmodified upstream loader/runner —
  the js/ts-extension compatibility layer. Since E3S2 it no longer reads or
  routes the agent dir's `models.json`, and since the E3S5 follow-up (D11,
  PO 2026-11-24) it has no direct models.json access **at all** — the
  sidecar's upstream `ModelRuntime` is created with `modelsPath: null`
  (the runtime skips the load; its builtin oauth catalog is independent of
  the file) — model providers are the core's (E3S1), and the core is the
  **single source of truth for models.json (D11, answered by the PO
  2026-11-24)**: the bridge never uses models.json data; if the sidecar
  ever needs it, the core passes it via the `init` payload. Its only MCP
  duty is to forward `pi.registerMcpServer` registrations to the core
  (`mcp_server_register` — the core hosts them, D13). Since E3S5 its built-in
  mcp extension +
  `mcpConfig` registration path are gone (the core is the single source of
  truth for MCP, D13); since E3S4 it no longer advertises or routes the
  `kimi-coding` oauth builtin (core-owned — D15), and since E4S2 (M15)
  neither for the other four (radius, github-copilot, xai, meta) — those
  are core provider plugins now, so the sidecar's final form is
  **js/ts-extensions-only** (D15 answered 2026-11-24). A separate helper in the
  same tree (`sidecar/auth-login.mjs` — not the bridge sidecar) runs the
  unmodified upstream terminal auth-login flow for the providers the core and
  plugins do not own (Node required; parity audit 2026-11, §2 #27). Its
  remaining
  built-in extension hosting
  (codemode) is itself js/ts and stays until its own
  core-native story (E5S17); tool-search is core-native since
  E5S15 — `src/tool_search.rs` ports the upstream BM25 ranker + `tool_search`
  tool, the MCP host declares it while searchable (`codemode`/`deferred`)
  tools exist and a call declares the matches (the sidecar's built-in
  hosting was removed; the Rust-only run therefore keeps tool discovery) —
  and llama is core-native since E5S16 — `src/provider/llama.rs` ports the
  upstream llama provider side (router catalog + HuggingFace download + the
  OpenAI-wire streaming driver at `{server}/v1`), the sidecar's built-in
  hosting was removed (the Rust-only run therefore keeps local llama models).
- **Bridge:** NDJSON over stdio,
  [bridge protocol v6](./bridge-protocol.md) — handshake with
  `protocolVersion` + capability negotiation, `ready` catalog
  (tools/commands/shortcuts/flags/providers/events), blocking "decision"
  commands and fire-and-forget events, `Running`/`Degraded`/`Stopped` peer
  state ([src/client.rs](https://github.com/ripmav/pi-rust/blob/main/src/client.rs)).
  Since WP-1207 the core runs these as an N-peer runtime
  ([`src/bridge.rs`](https://github.com/ripmav/pi-rust/blob/main/src/bridge.rs),
  `BridgeRuntime`): one `BridgeClient` state machine per peer, the sidecar
  is peer #0 with unchanged behavior; F&F fan-out to subscribed peers,
  decisions combined in architecture order, the model tool set merged
  across peers (collision → later peer's tool dropped + diagnostic).
  Since WP-1208 the core OWNS extension discovery (below) and spawns the
  discovered user Rust peers, which join as peers #1..N in discovery scan
  order over the same transport seam.

## Server control (E7, ADR 0008)

The p4-shaped server runs as `pi-rust serve` (the foreground daemon on the
private `server.sock` channel — E7S1/E7S2) under `pi-rust supervise` (the
detached supervisor: process group, crash-restart 1/2/4/8/16 s, start-check
refusal — E7S3), with one worker per session (E7S4). Since E7S5 the
user-facing control surface is `pi-rust start|stop|restart|status|list|paths`:
`start`/`stop`/`restart` drive the SUPERVISOR process (the pid-file contract
`<data-dir>/supervisor.pid` — a live recorded pid refuses a second
supervisor; stop = SIGTERM on POSIX / a `stop.request` file the supervisor's
poller consumes on Windows, which also terminates the recorded child),
while `status`/`list`/`paths` are CHANNEL queries (the `list` + `paths`
commands join `ping`/`status` + the worker-control set; `stop` is NOT a
channel command — it must work while the serve child crash-loops, the socket
silent). `list` enumerates the session store through the existing listing;
`paths` reports the resolved canonical file layout (below — E7S6). Details:
ADR 0008, the E7 epic rows in [`epics.md`](./epics.md), the test matrices in
[`tests/`](./tests/) (`e7s5-server-control-cli.md`, `e7s6-file-layout.md`
and siblings).

### File layout (E7S6)

Pi's files live in the p4 config/data/state/cache layout mapped to pi-rust
paths (the p4 `paths.md` — "the one statement of the layout" — mapped, not
copied): the family folder is **`pi-rust`** under each platform's roots —
CONFIG is the unchanged upstream-compat agent dir (`~/.pi/agent`, where the
session store `<agent-dir>/sessions` stays — the documented divergence from
p4, which puts stores in data), DATA is the platform data root
(`$XDG_DATA_HOME`/`~/.local/share` on Linux, `~/Library/Application
Support` on macOS, `%LOCALAPPDATA%` on Windows — `server.sock`,
`supervisor.pid`, the server state), and STATE/CACHE (`~/Library/Logs` /
`~/Library/Caches`, `$XDG_STATE_HOME`/`$XDG_CACHE_HOME` with the `~/.local/state`
/ `~/.cache` defaults, `%LOCALAPPDATA%\pi-rust\logs|cache`) are mapped and
reported by `pi-rust paths` but NOT created (nothing writes there yet). The
XDG variables move their kind when absolute (unset/empty/relative → the
default); macOS reads no variable; `--data-dir` overrides the data kind.
Every dir pi-rust creates is **0700** (an existing dir keeps its mode); the
data dir refuses the home dir / a filesystem root. A unix socket path over
the system's limit (~108/103 bytes) binds and connects through p4's
**short-path symlink** — a hash-named link to the data dir in a
user-private folder (`$XDG_RUNTIME_DIR`/`pi-rust`, macOS's per-user temp
folder); the socket file stays in the real 0700 data dir, and the
Windows pipe name (a fixed-length hash) makes the link a documented no-op.
The provisional E7S1 data dir (the platform config folder) never shipped and
is orphaned — no migration. Details: `src/server/layout.rs` +
`src/server/shortlink.rs`, the matrix [`tests/e7s6-file-layout.md`](./tests/e7s6-file-layout.md).

## Extension path — current (TS via sidecar, Rust as peers)

- **Discovery** (owned by the CORE since WP-1208, ADR 0004): `<cwd>/.pi/extensions`
  (project scope) → agent dir (`PI_CODING_AGENT_DIR`/`<agentDir>/extensions`)
  → `--extension-dir` entries, alphabetical within each dir. The core
  classifies each candidate: a directory with a `pi-ext.toml` manifest → a
  Rust peer (spawned by the core, bridge v7 over stdio, ADR 0001); other TS
  shapes → the explicit list handed to the sidecar in the v7 `init`
  (`init.extensions`, `kind: "ts"`). The sidecar loads EXACTLY that list for
  v7 inits (own discovery disabled). A missing/invalid manifest or bin is a
  clean diagnostic + skip (never a crash; the other extensions still load).
- **Trust:** WP-1102 (reused, no fork) — untrusted project-scope content has
  zero behavioral effect. The core sends the resolved decision as
  `init.projectTrusted` and the sidecar excludes untrusted project-scope TS
  extensions; project-scope RUST extensions are gated at the core's
  classification step (never spawned when untrusted — zero effect). Agent-scope
  and `--extension-dir` (CLI) scope are not trust-gated (mirrors the TS side).
  WP-1103: trusted project `.pi/` config (settings, MCP) is applied by the core;
  the core hosts the merged MCP config itself (the sidecar hosts no MCP servers —
  E3S3/E3S5, D13 final form).
- **Degradation:** sidecar crash or unanswered blocking command → `Degraded`
  (extension tools dropped, decisions resolve to protocol defaults, no
  respawn); clean shutdown or failed handshake → `Stopped`. A **spawn
  failure is also `Stopped` and not fatal** (E3S1; **D10, answered by the
  PO 2026-11-24 — non-fatal by decision**: the core is standalone by
  design, the sidecar is only the js/ts-extension layer) — the run
  continues Node-free (built-ins + core-native models.json providers).

## Extension runtime (E1S2–E1S5)

Implemented in full (E1 delivered): the `pi-ext` framework crate
(E1S2, WP-1201–1206), the N-peer runtime (WP-1207), core-owned discovery +
protocol v7 + the trust gate (WP-1208), the six bridge-matrix ports as
core extensions (WP-1209, WP-1212–1216; [porting
guide](core-ext-porting-guide.md)) and the authoring scaffolding +
docs (WP-1217: `pi-rust ext new`, [ext-authoring.md](ext-authoring.md)).

### Core extensions (in-process, ADR 0005 + ADR 0006)

- The six bridge-matrix ports, one cdylib each:
  `libpi-ext-<name>` for `hello`, `permission-gate`, `claude-rules`,
  `prompt-customizer`, `with-deps`, `plan-mode`. `hello` is ported
  (WP-1209) and loaded in the core (WP-1210); `permission-gate`
  (WP-1212) and `claude-rules` (WP-1213) are ported + shipped in the
  release; the rest follow (WP-1214–1216). Packed into the release
  alongside the binary.
- Install layout (relative to the binary, like the sidecar):
  `<install>/core-ext/libpi-ext-<name>.{so,dylib,dll}` +
  `<install>/core-ext/manifest.json` (name, `apiVersion`, sha256 per
  library — the strict shape the loader verifies); override dir
  `PI_RUST_CORE_EXT_DIR` (mirrors `PI_RUST_SIDECAR`); discovery walks
  upward from the executable's dir (a packed binary finds its own
  `core-ext/` before a cwd source-dir shadow — the v1.4.0 release
  smoke), then from `cwd`.
- Load (WP-1210): after config + trust resolution, before the first
  session event; the host-side loader is `pi-ext::host`
  (`CoreExtRegistry`, driven by the core from `src/coreext.rs` via
  `CoreExtHost`): the manifest sha256 + `apiVersion` gate every library
  (a missing/invalid manifest refuses ALL; a mismatched sha256, an
  unlisted library or a wrong `apiVersion` refuses that library — never
  a silent load), `dlopen` in name order; a faulted library is skipped
  + logged, the session continues.
- **C ABI:** one entry point, `pi_ext_core_init_v2(const PiCoreApi*) -> int`.
  `PiCoreApi` is a fixed C struct of function pointers mirroring the bridge
  command surface: `register_tool`, `on(event)`, `register_command`,
  `register_shortcut`, `register_flag`/`get_flag`, `ui_request`,
  `send_user_message`, `append_entry`, `set_active_tools`, `exec`, … The
  extension keeps its state behind an opaque `user_data` pointer.
- **Payloads cross as JSON** — the same wire types the bridge uses (one
  source of truth in `pi-ext`, ADR 0003): the in-process transport replaces
  stdio with function pointers, nothing else. Decision handlers return
  `result` (or null); fire-and-forget handlers return nothing.
  The full contract (structs, payload shapes, ownership, error and fault
  conventions, the host-side loader, the install layout, the decision
  order, the sidecar-skip rule) is
  [core-extension-abi.md](core-extension-abi.md).
- **First slot in the architecture order:** the loaded registry is FIRST
  (core extensions → sidecar → user Rust peers) across the merged
  surfaces — the model tool set, decision events, F&F fan-out, the routed
  `command`/`shortcut`/`extension_tool_call`/`provider_stream` requests
  (a core extension runs in-process), provider models and flags. The TUI
  consumes core-ext registrations through the same path as a peer's
  (the slash menu + the shortcut loop are fed from the runtime's
  architecture-order aggregations; core panes render on the TUI's pane
  surface). A faulted extension contributes nothing anywhere (owner
  lookups skip it).
- **Rust-only sidecar-skip:** no TS extension discovered + Rust-native
  work present (a Rust user peer or packed `core-ext/` libraries) → NO
  Node process is spawned (a run without ANY extensions still spawns the
  sidecar — its js/ts built-ins keep working until their own core-native
  stories; the pre-scan is file-based, the dev tree's source dirs never
  trigger it). Details:
  [core-extension-abi.md](core-extension-abi.md#the-rust-only-sidecar-skip-rule).
- **Fault boundary:** every core→extension call is wrapped in
  `catch_unwind` on **both** sides — the trampoline catches inside the
  cdylib (a panic unwinding across the DSO boundary is a *foreign
  exception* the host's Rust runtime cannot catch — it would abort), and
  the host wraps the call as the ADR safety-net backstop. A faulted
  extension is marked (extension flag + host marker via the
  `extension faulted` error prefix), skipped for the rest of the session
  and logged (memory faults are not catchable — accepted per ADR 0006;
  CI dlopen test + full suite gate these libraries instead).

### User Rust extensions (subprocess, ADR 0001)

- **Authoring:** `pi-rust ext new <name>` (WP-1217) scaffolds a standalone
  crate (tool + command + event handler + `pi-ext.toml` + standalone
  NDJSON harness — `cargo test` green out of the box); the authoring
  guide (discovery, trust, UI, versioning, standalone running) is
  [ext-authoring.md](ext-authoring.md).
- **Discovery is owned by the core** (target): it scans the same three
  locations and classifies each candidate — a directory with a `pi-ext.toml`
  manifest → Rust peer; TS shapes → sidecar list.
- **Manifest** (`<ext-dir>/<name>/pi-ext.toml`):
  ```toml
  name = "my-ext"
  description = "..."
  bin = "my-ext"          # executable in this dir (string), or a [bin] table keyed by target triple
  ```
- **Runtime:** one process per extension, spawned at startup in parallel,
  bridge protocol over its stdio with the same `init`/`ready` handshake and
  per-peer `Running`/`Degraded`/`Stopped` semantics (no respawn). Implemented
  (WP-1207: `BridgeRuntime` — per-peer state machines, fan-out, decision
  combination, tool merge, per-peer Degraded/Stopped; WP-1208: discovery +
  protocol v7).
- **Protocol v7** (delta over v6, shipped with the core): `init` gains
  `extensions: [{ path, kind: "ts" }]` — the core sends the explicit TS list
  and the sidecar loads exactly that (no own discovery). Everything else v6.

### Event flow

- **Fire-and-forget events:** fanned out to core extensions and to every
  subscribed peer (per `ready.events`), as today.
- **Decision events** (`tool_call`, `before_agent_start`, …): handlers run in
  a fixed order — core extensions (name order) → sidecar → user Rust peers
  (path-sorted). The first `block` wins; other results combine in order
  (bridge combination semantics).
- **Tool set:** tools from all sources merge into the model's tool set; a
  name collision across sources drops the later source's tool and logs a
  diagnostic.
- **UI:** one dialog round-trip for the sidecar (today's
  `extension_ui_request`); user Rust peers use the protocol's `ui`
  capabilities; core extensions call the vtable `ui_request` synchronously
  (core routes to the TUI or applies the headless default).

## Provider plugins (E4S1, D16 option 1)

Provider implementations can ship as **plugins**: Rust cdylibs the core
loads in-process at startup (the ADR 0005/0006 pattern applied to
providers). Contract: [`docs/provider-plugin-abi.md`](provider-plugin-abi.md).

- **Loading:** `<exe dir>/providers/` (the bundled dir next to the installed
  binary) then
  `<agentDir>/providers/` (user dir) — name collision: the user dir wins,
  override logged. Every failing plugin file (unreadable, missing entry
  symbol, `abi_version` mismatch, bad `list_models` JSON, panic) is a typed
  log line; the run continues with the remaining providers.
- **Registry + dispatch:** plugin models merge into the model registry
  (bundled catalog + `models.json` + plugins; per-id limit unchanged) and
  are selectable exactly like built-ins (`--provider`/`--model`, TUI
  picker, `settings.json`). The core resolves the credential (auth.json)
  and drives a `ProviderDriver::Plugin` — the vtable stream
  (`stream_open`/`stream_next`/`stream_close`) runs from a blocking task;
  **plugin streams never cross the sidecar bridge** (Node-free, incl. with
  the sidecar degraded).
- **Login:** `pi-rust auth login <plugin-provider> [--api-key]
  [--no-browser]` — the core owns the UX (URL print, browser, poll loop)
  and stores the returned credential in `auth.json`; the plugin only
  performs protocol steps (`auth_start`/`auth_status`) and never touches
  the credential store.
- **Trust (v0):** in-process with the same trust level as compiled-in
  builtins (the user's own dirs) — no sandbox; a faulty plugin can take
  down the run (ADR 0006 risk profile; panics are caught and become typed
  errors).
- **Reference implementation:** `plugin-samples/openai-compat/`
  (crate `pi-sample-compat`, provider `sample-compat`) — standalone crate
  (own workspace) so the normal build stays lean; the e2e
  (`tests/provider_plugin.rs`) builds it on demand.
- The compiled-in builtins (openai/anthropic/google/bedrock) stay
  compiled-in for the MVP (D16 option 1); E4S2 adds the four remaining
  oauth builtins as plugins, E4S3 (backlog) the rest.

## Workspace layout

```
pi-rust/
├── Cargo.toml        # [workspace] + root binary crate `pi-rust` (existing paths unchanged)
├── src/              # core
├── sidecar/          # Node sidecar (unchanged in E1)
├── pi-ext/           # public API crate (ADR 0003): pi+ctx surface (ADR 0002),
│                     #   bridge wire types, v6 process client (user target),
│                     #   core vtable binding (cdylib target)
├── core-ext/         # the six core extensions, one cdylib crate each (ADR 0005)
│   ├── hello/  permission-gate/  claude-rules/
│   └── prompt-customizer/  with-deps/  plan-mode/
└── plugin-samples/   # provider plugin samples (standalone crates, E4S1)
    └── openai-compat/  # pi-sample-compat: reference ABI v1 implementation
```

## Release & install

One packed payload per target: the stripped binary + `sidecar/` + `upstream/`
(the pinned, built tree; the package layout is documented in the [release
workflow](https://github.com/ripmav/pi-rust/blob/main/.github/workflows/release.yml));
`install.sh` unpacks it. Since WP-1210 the payload also carries `core-ext/`
for every **non-musl** target (the packed core extensions — all six ports,
`hello` → `plan-mode` — + the generated `manifest.json`;
[ADR 0005](./adr/0005-bridge-matrix-ports-as-core-extensions.md) +
[ADR 0006](./adr/0006-core-extensions-load-in-process-as-so.md)); the
release smoke run asserts the six `core extension … loaded` lines (musl
artifacts ship without `core-ext/`, D18), and CI `dlopen`s the core
libraries in a host process (`pi-ext` host suite + the example's CI
dlopen gate) before release.

## Cross-cutting

- **Config:** `PI_CODING_AGENT_DIR`, `PI_RUST_SIDECAR`, `PI_RUST_CORE_EXT_DIR`
  (new), `--extension-dir`, `<cwd>/.pi/`.
- **Trust:** WP-1102 gate applies to user extensions of both kinds
  (project-scope inert until trusted); core extensions are first-party and
  trusted by definition (ADR 0005, ADR 0006).
- **Logging:** protocol on stdout only; everything else on stderr via
  [src/corelog.rs](https://github.com/ripmav/pi-rust/blob/main/src/corelog.rs).
- **Build/CI** (the checks every PR must pass): `test` (OS matrix incl.
  Windows), `clippy`, `rustfmt`, `bench` (baseline compare,
  [benches/baseline.json](https://github.com/ripmav/pi-rust/blob/main/benches/baseline.json)),
  `fresh-clone` (README in a clean container). E1 adds: workspace build,
  `pi-ext` doc tests + catalog↔API parity test, CI dlopen test for the core
  libraries, and the `--bench` loop re-run against a Rust peer (E1S3).

## ADRs

| ADR | Decision | Status |
|---|---|---|
| [ADR 0001](./adr/0001-rust-extensions-as-bridge-subprocesses.md) | User Rust extensions run as per-extension subprocesses over bridge v6 | superseded for the core scope by ADR 0006 |
| [ADR 0002](./adr/0002-mirror-full-upstream-extension-api.md) | Full 1:1 mirror of the upstream `pi` + `ctx` API, parity test | accepted |
| [ADR 0003](./adr/0003-workspace-with-pi-ext-crate.md) | Cargo workspace; public `pi-ext` crate; shared wire types | accepted |
| [ADR 0004](./adr/0004-rust-extensions-share-discovery-and-trust.md) | Rust user extensions discovered in the existing locations under the same trust gate | accepted |
| [ADR 0005](./adr/0005-bridge-matrix-ports-as-core-extensions.md) | Six bridge-matrix ports as bundled core extensions | accepted |
| [ADR 0006](./adr/0006-core-extensions-load-in-process-as-so.md) | Core extensions packed into the release, loaded in-process as `.so` | accepted |
