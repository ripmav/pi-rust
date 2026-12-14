# pi-rust

Rust port of [pi](https://github.com/earendil-works/pi) with a compatibility
layer: original pi extensions (TypeScript, unmodified) run unchanged against
the new Rust core.

**Status (M11, 2026-11):** M1–M11 delivered — interactive TUI (ratatui),
real model providers (native upstream wires), full built-in tool set,
MCP (stdio + HTTP), extension `registerProvider` invocation, compaction,
upstream session-file compat, skills, RPC mode, print/json output,
project trust + project `.pi/` config under the gate, perf baseline in
CI, security audit, release pipeline (5 targets + install script).
Upstream pin: `earendil-works/pi @ 64a15f4`.

## Install

### From a release (recommended)

```sh
curl -fsSL https://raw.githubusercontent.com/ripmav/pi-rust/main/install.sh | bash
# or pin a version:
curl -fsSL https://raw.githubusercontent.com/ripmav/pi-rust/main/install.sh | PI_RUST_VERSION=vX.Y.Z bash
```

Installs to `~/.local/share/pi-rust`, links `~/.local/bin/pi-rust` (both
overridable with `PI_RUST_INSTALL_ROOT` / `PI_RUST_BIN_DIR`). Targets:
Linux x86_64 (gnu), Linux arm64 (musl), macOS x86_64 + arm64, Windows
x86_64 (msvc). Requires bash, curl, tar and **node ≥ 22.19** (the
extension sidecar runs on Node; the tarball ships the built `upstream/`
tree, the four provider plugins in `providers/` (radius, github-copilot,
xai, meta — the bundled OAuth logins) and the core extensions in
`core-ext/` (`hello` + `permission-gate` + `claude-rules` + `prompt-customizer`
+ `with-deps` + `plan-mode` + `manifest.json` — loaded in-process
by the core at startup, no sidecar needed), no npm install
needed). Exception: the Linux arm64 (musl) tarball has no `providers/`
or `core-ext/`
— a static musl binary cannot dlopen, so the plugins could never load
there (their logins degrade to the typed "plugin not found" path;
D18 answered 2026-11-28: the musl core will be built dynamically and
the plugins bundled for musl — **E4S4**, until then this is the
interim state).

**Windows (WP-1008):** `install.sh` stays POSIX-only (upstream ships no
Windows installer either) — download the
`pi-rust-<tag>-x86_64-pc-windows-msvc.tar.gz` artifact, extract it, put
the directory on `PATH` and run `pi-rust.exe` (node ≥ 22.19 on PATH).
The `bash` tool uses the system bash (Git Bash on the CI runners); the
PTY-based TUI tests are Linux/macOS-only, so TUI on Windows is covered by
a manual smoke checklist, not automation.

### From source (fresh clone)

Prerequisites: Rust stable, Node ≥ 26 (the upstream build target), npm.

```sh
git clone https://github.com/ripmav/pi-rust && cd pi-rust

# 1. Build upstream once (the sidecar runs its dist/ — the bundled model
# catalog is the committed catalog/data/ snapshot, D14; no npm generation
# needed for the Rust build):
mkdir upstream && git -C upstream init && git -C upstream remote add origin https://github.com/earendil-works/pi.git
git -C upstream fetch --depth 1 origin 64a15f4bee63d761d5398bf4126ea63abef0dc98
git -C upstream checkout --detach FETCH_HEAD
cd upstream && npm ci --no-audit --no-fund && npm run build && cd ..

# 2. Build + run:
cargo build --release
./target/release/pi-rust --provider fake --prompt "hi"   # fake model, no API keys
```

The sidecar is found by walking up from the cwd, then from the executable's
directory (`sidecar/index.mjs`).

## Quickstart

Prerequisites: as above (fresh clone).

```sh
# Run the test suite (spawns real sidecar + unmodified upstream extensions):
cargo test                 # in-crate + e2e (unmodified extensions) + rpc diff + PTY + skills + cli reference
node sidecar/smoke.mjs     # sidecar protocol assertions (fake core)

# Headless one-shot with a real provider:
OPENAI_API_KEY=... cargo run --release -- --provider openai --model gpt-4o --prompt "hello"

# Interactive TUI on a TTY (no one-shot flags):
cargo run --release --

# Scenario mode with an unmodified upstream example extension:
cargo run -- --extension-dir upstream/packages/coding-agent/examples/extensions/hello.ts \
  --scenario scenario.json
```

### First run (fresh install)

A **fresh install** (the default agent dir `~/.pi/agent` has no
`settings.json` and no `auth.json`) never silently boots into the `fake`
echo model (E5S18, audit P0-1):

- **Interactive** (`pi-rust` on a TTY): a first-run wizard asks for the
  theme (dark/light), then what to use — a provider (shows the
  `pi-rust auth login <provider>` command; `--no-browser` prints the URL
  for headless hosts), the fake test model (marked `fake/fake (test
  model)` in the status bar), or skip. Finishing writes
  `~/.pi/agent/settings.json` — the wizard never repeats while either
  `settings.json` or `auth.json` exists (a migrating pi user is
  unaffected).
- **Non-interactive** (`--prompt`/`--scenario`/`--mode json|rpc`, no
  `--provider`): a typed, actionable error names `auth login`,
  `settings.json` and `--provider` (exit 1) instead of echoing.
- **Hermetic runs** (`--agent-dir`, `$PI_CODING_AGENT_DIR`, `--isolated`)
  are never gated — the `fake` model stays the implicit default there
  (upstream parity: an agent-dir override skips first-time setup).

## Architecture

```
┌────────────────────────────┐   NDJSON over stdio    ┌───────────────────────────────────┐
│  pi-rust core (Rust)       │ ─────────────────────► │  sidecar (Node)                   │
│  - agent loop, model driver│ ◄───────────────────── │  - ORIGINAL upstream extension    │
│  - built-in tools: bash,   │  commands / responses  │    loader + ExtensionRunner,      │
│    read, write             │  / events / dialogs    │    unmodified extensions          │
│  - session (upstream v3)   │                        │  - ExtensionAPI (headless slice)  │
└────────────────────────────┘                        └───────────────────────────────────┘
```

- **Core (Rust)** owns the agent loop, the (fake) model, built-in tools, and
  session persistence. It is the RPC client.
- **Sidecar (Node)** runs the *original, unmodified* upstream extension loader
  (`packages/coding-agent` built `dist/`) and `ExtensionRunner`. It is the RPC
  server. It never talks to a model and never writes session files.
- **N-peer runtime (M12, WP-1207):** the core's bridge layer
  ([`src/bridge.rs`](src/bridge.rs)) runs N bridge peers — the sidecar is
  peer #0, Rust extension subprocesses (each speaking the same bridge v6
  over its stdio, ADR 0001) join as further peers. One state machine per
  peer (`Running`/`Degraded`/`Stopped`, no respawn), F&F fan-out to the
  subscribed peers, decisions combined in architecture order (the in-core
  slot → sidecar → user peers path-sorted; first `block` wins), the model
  tool set merged across peers (a name collision drops the later peer's
  tool + logs a diagnostic). A degraded peer's tools are dropped and its
  decisions resolve to protocol defaults; the other peers continue. Today
  the cli wires the sidecar only — user-peer discovery lands in WP-1208.
- Protocol: **bridge protocol v0** — NDJSON over stdio, framing and event
  shapes borrowed from upstream's own headless RPC mode. Full spec:
  [`docs/bridge-protocol.md`](docs/bridge-protocol.md).
- **Provider plugins (M15, WP-1501/WP-1502):** provider implementations can
  also ship as Rust cdylibs loaded in-process by the core — see
  [Provider plugins](#provider-plugins-m15-wp-1501) below and the ABI
  reference [`docs/provider-plugin-abi.md`](docs/provider-plugin-abi.md).
  Since WP-1502 (E4S2) the four oauth builtins — radius, github-copilot,
  xai, meta — ship this way (bundled in `<exe dir>/providers/`), so they
  work without Node.
- Upstream pin: `earendil-works/pi @ 64a15f4` (shallow clone in `upstream/`,
  gitignored). The sidecar imports the built `dist/`, so **upstream must be
  built** before running (below). Bumping the pin may require re-checking the
  import surface (`discoverAndLoadExtensions`, `createEventBus`,
  `ExtensionRunner`, `wrapRegisteredTools`, `buildSystemPrompt`,
  `normalizeBuildSystemPromptOptions`). The bundled model catalog is the
  **committed `catalog/data/` snapshot** (D14, 2026-11-24): deterministic
  builds, no live models.dev — refresh via the re-pin procedure in
  [`catalog/README.md`](catalog/README.md).

## Extension compatibility guide

Unmodified upstream extensions run "wie gewohnt". The contract table from
the [vision doc](roadmap/00-vision.md), with the status per delivered
milestone (all milestone stacks are merged into `main`):

| Extension API | Status |
|---|---|
| `on(event)` for all catalog events | ✅ M1 |
| `registerTool` (TypeBox schemas, nested `ctx.executeTool`) | ✅ M1 |
| `registerCommand`, `registerFlag`/`getFlag` | ✅ M1 |
| `sendMessage`/`sendUserMessage`, `appendEntry` | ✅ M1 |
| session name, `exec`, `getSettings` | ✅ M1 |
| `setModel`, thinking level (gated on core ack) | ✅ M1/M2 |
| model providers: all bundled wires (table below) | ✅ M2/M4 |
| runtime `setModel` switching (bundled + extension providers) | ✅ M4/M7 |
| upstream session-file format, `--resume`/`--fork` | ✅ M3 |
| `~/.pi/agent` config, model catalog, auth storage | ✅ M3 |
| built-in tools parity (read/write/edit/bash) | ✅ M5 |
| remaining built-ins (grep/find/ls + Windows `powershell`) + tool selection — `defaultTools` (upstream array form; bare names replace, `+name`/`-name` modify), `--tools`/`-t` (allowlist or modifiers), `--exclude-tools`/`-xt` (name/`*` patterns), `--no-builtin-tools`/`-nbt`, `--no-tools`/`-nt`; the default model set stays the upstream four, the full registry (eight) is the selection/override target; divergences: no `ensureTool` auto-download (`rg`/`fd` must be on PATH), no Windows `minimatch` fallback | ✅ E5S4 |
| real human dialog answers (select/confirm/input/editor) | ✅ M6 (TUI) |
| TUI: themes, keybindings, pickers, slash commands, print/json modes | ✅ M6 |
| `registerProvider` (custom providers invoked) | ✅ M7 |
| custom providers from `~/.pi/agent/models.json` (custom endpoints — no extension shim required) | ✅ M13/M14 (core-native since E3S1; every wire API since E5S7; the M13 sidecar route was removed in E3S2) |
| core-native `models.json` (the core parses the JSONC itself and streams the provider's wire API through the built-in driver — no Node/sidecar needed; E5S7: the full upstream field surface — `headers`/`authHeader`/`oauth`/`inputLimits`/`cost.tiers`/`modelOverrides`/model-level `api`/`baseUrl` — and every wire API family the core has a driver for, not only `openai-completions`; since E3S2 the sidecar no longer advertises or routes models.json providers, and since the E3S5 follow-up the sidecar's `ModelRuntime` runs with `modelsPath: null` — no direct models.json access at all, D11) | ✅ M14 (E3S1/E3S2 + E3S5 follow-up + E5S7) |
| core-native MCP hosting (the core connects + drives the configured `mcpServers` itself — stdio + streamable HTTP, upstream naming/schemas/exposure, native tool execution, works with the sidecar degraded; since E3S5 the core is the ONLY MCP connector, and since the E3S5 follow-up also the extension-registered ones (`pi.registerMcpServer` forwarded over the bridge, `mcp_servers_change` carries the full set); `oauth`/`auth` servers are skipped with a warning, D17; since E5S9 also the three resource tools (`list_mcp_resources`/`list_mcp_resource_templates`/`read_mcp_resource`, stdio servers), the agent-dir `mcp.log` (server `notifications/message` lines), the `mcp_servers` system-prompt section, the `/mcp` TUI status report, and the `pi mcp add/remove/list` CLI — OAuth `login`/`logout` are typed rejections until E3S6) | ✅ M14 (E3S3/E3S5 + E3S5 follow-up) + E5S9 v0 slice (WP6) |
| core-native oauth builtins (`kimi-coding` end-to-end: device-flow account login, auth.json storage, token refresh + rotated write-back, streaming through the built-in driver — no Node, works with the sidecar degraded; the other four — radius, github-copilot, xai, meta — since E4S2 (M15) run as **provider plugins** with the same core-side login/refresh/storage, D15 answered 2026-11-24) | ✅ M14 (E3S4/E3S5) + M15 (E4S2) |
| core-native llama.cpp provider (`--provider llama` — the upstream llama provider side ported: the local router's catalog + HuggingFace GGUF download path + OpenAI-wire streaming at `{server}/v1` through the built-in driver; the sidecar's built-in llama hosting is removed; works without Node — ADR 0007/D22) | ✅ M14 (E5S16, WP8) |
| sidecar mcp hosting removed + E3 end-state sidecar-degraded regression (the core is the single source of truth for MCP — the sidecar hosts no MCP servers; a Node-free run carries providers + MCP + the core-owned oauth builtin) | ✅ M14 (E3S5) |
| **final sidecar form: js/ts-extensions-only** (the four wire-API-less oauth builtins' sidecar advertise/route branches removed in E4S2, M15 — they are core provider plugins now; a Node-free run streams all five oauth builtins) | ✅ M15 (E4S2) |
| `registerMcpServer` (real MCP transport: stdio + HTTP) | ✅ M7/M8 (config servers core-hosted since E3S3; extension-registered servers are forwarded to the core since the E3S5 follow-up — the core hosts them exactly like config servers, a failed forward is a typed extension-side error) |
| compaction events + auto-compaction | ✅ M7 |
| `registerShortcut` (wired TUI actions) | ✅ M7 |
| skills (`SKILL.md` discovery, `/skill:<name>`) | ✅ M8 |
| RPC mode (upstream NDJSON command protocol) | ✅ M8 |
| headless-safe API slice: `pi.events`, `registerMcpServer`, dialogs with upstream defaults | ✅ M1 (no-TTY runs answer with upstream defaults) |
| `ctx.ui.custom` (descriptor pane: title/lines/list/input, live updates, keys; dialog-like timeout) | ✅ M10 (TUI; headless keeps the upstream noOp — WP-707 subset, full component model stays a non-goal) |
| `auth login` (terminal login flow, upstream unmodified) + oauth credentials (login, use, refresh) | ✅ M10/M14 (`kimi-coding` is core-native since E3S4 — device-flow account login, auth.json storage, refresh + rotated write-back and streaming all in the Rust core, works with the sidecar degraded; the other four — radius, github-copilot, xai, meta — since E4S2 (M15) log in through their **provider plugins** (device-code flow, the user code is printed) and stream through the plugin's wire API(s) — core-driven end-to-end, no Node, D15 answered 2026-11-24) |
| project `.pi/` config under the trust gate (D8 project skills now; the settings merge + project MCP are WP-1103) | ✅ M11 (gate, flags, `/trust`, store — WP-1102; settings merge + project MCP — WP-1103) |

Evaluated, documented v0 limits: `ctx.ui.custom` full component model (mouse, focus trees, overlays — WP-707 decision memo in
`odd/tasks/m7-extension-completeness.md`; the descriptor subset ships in M10), bundled extensions beyond `mcp`
(WP-708), `AWS_PROFILE`
(typed rejection). Full out-of-scope list:
[`docs/bridge-protocol.md` §Out of scope](docs/bridge-protocol.md).

### Rust extensions (M12, E1)

New extensions can be written in **Rust**: a separate process the core
spawns over the bridge protocol (`pi-ext.toml` marker, discovered in the
same locations under the same trust gate — [ADR 0001](docs/adr/0001-rust-extensions-as-bridge-subprocesses.md),
[ADR 0004](docs/adr/0004-rust-extensions-share-discovery-and-trust.md)).
`pi-rust ext new <name>` scaffolds a working skeleton (tool + command +
event handler + manifest + standalone test harness) that compiles and
passes its harness out of the box; the full authoring guide — discovery
paths, trust, the UI surface + no-UI defaults, versioning, the standalone
NDJSON protocol — is
[`docs/ext-authoring.md`](docs/ext-authoring.md). Porting an existing
upstream TS extension to a bundled core extension (cdylib): the
[`docs/core-ext-porting-guide.md`](docs/core-ext-porting-guide.md).

### Agent dir, `~/.pi` and extension discovery

The core's **agent dir** resolves like upstream `getAgentDir`:
`--agent-dir` > env `PI_CODING_AGENT_DIR` > `~/.pi/agent`. **By default the
core reads your real `~/.pi/agent`** (M3): `settings.json` (defaults),
`auth.json` (credentials, see below), `models.json` (custom providers —
parsed natively by the core since M14/E3S1), `sessions/` (session files) and
`prompts/` (templates) — and the sidecar's extension discovery follows the
upstream three-stage order: (1) `<project>/.pi/extensions/`, (2)
`<agent-dir>/extensions/`, (3) explicit `--extension-dir` paths (deduped by
resolved path), so your global extensions in `~/.pi/agent/extensions/` load.
Run with `--isolated` for a fresh temp agent dir instead (the M1 hermetic
behavior — used by all tests). Individual extensions can of course still
access `~/.pi` themselves (the sidecar is a regular Node process).

### Project trust (M11, WP-1102)

Project-local config is trust-gated (upstream parity): untrusted
`<cwd>/.pi/` content has **zero behavioral effect**. The trust-requiring
resources are every project surface pi-rust reads (D2): `settings.json`,
`mcp.json`, `skills`, `prompts`, `extensions` under `<cwd>/.pi/`.

- **Store:** `<agentDir>/trust.json` —
  `{ "<canonical-path>": true | false | null }`, per-path with
  **nearest-ancestor** lookup (a decision for a parent dir covers
  everything below it; `null` clears). No file lock — pi-rust is
  single-process (documented D1 deviation).
- **Resolution order** (upstream `resolveProjectTrusted`): CLI override —
  `--approve`/`-a` (trust for this run) / `--no-approve`/`-na` (deny for
  this run) → no trust-requiring resources → trusted (clean dirs never
  prompt) → stored decision → `defaultProjectTrust` setting (`"ask"`
  default, `"always"`, `"never"`) → interactive prompt → headless →
  **not trusted** (default-deny, D7). There is no `project_trust`
  extension event in v0 (D3 — project extensions load only *after*
  resolution and only when trusted, so no untrusted project extension
  can answer the decision).
- **Interactive (D6):** the startup prompt (5 options in upstream
  order/labels, incl. "Trust parent folder (X)" and the session-only
  variants — non-session-only selections persist, session-only apply to
  the run without writing) appears only when resolution reaches the
  interactive ask step; `/trust` re-opens the selector, persists the
  decision and reports `Saved trust decision: trusted|untrusted. Restart
  pi for this to take effect.` (no live re-resolve). An untrusted run
  with trust-requiring resources shows one warning line in the
  transcript.
- **Behavior change (D8 + D2):** project skills `<cwd>/.pi/skills`,
  project prompts `<cwd>/.pi/prompts` and project extensions
  `<cwd>/.pi/extensions` are now loaded **only when trusted**
  (agent-dir and CLI/`--extension-dir` resources are unaffected).
  Untrusted projects with such resources no longer load them.

**Project `.pi/` config under the gate (WP-1103):** for **trusted**
projects only, pi-rust now also reads the two config files:

- **`<cwd>/.pi/settings.json`** — merged over the agent-dir settings,
  project values win per field (the documented WP-307 precedence).
  An invalid project file is rejected with a logged message naming the
  path; the session continues with the global settings (upstream
  semantics — load errors are never fatal). Unknown top-level keys in
  either settings file get a one-time stderr diagnostic naming the key
  (E5S21 — set upstream fields like `steeringMode` are seen, not
  silently dropped).

**Settings fields consumed (E5S21 + E5S13):** beyond `defaultProvider` /
`defaultModel` / `defaultThinkingLevel` / `theme` / `defaultTools` /
`defaultProjectTrust`, pi-rust now consumes: `sessionDir` (session files
land directly under it — the upstream flat layout; the TUI `/resume`
picker and `--list-sessions` look there too; the `--session-dir` flag
arrives with E5S12 and shares the same path), `compaction`
(`enabled`/`reserveTokens`/`keepRecentTokens` — the auto-compaction
knobs; an explicit `enabled: false` disables it), `shellPath` (the shell
the bash tool spawns, `~` expanded), `hideThinkingBlock` (the TUI
starts with thinking blocks collapsed), `retry` (the upstream `retry.*`
policy — E5S13, see [Provider wire fidelity](#provider-wire-fidelity-e5s13-compat-retry-cache))
and `cacheWarming` (`off`/`streaming`/`idle` — E5S13, same section). The pi process sets the upstream
markers for child processes (`PI_CODING_AGENT=true`, `AI_AGENT=pi`), and
the bash tool injects the per-session env into its shell child
(`PI_SESSION_ID`/`PI_SESSION_FILE`/`PI_PROVIDER`/`PI_MODEL`/
`PI_REASONING_LEVEL`; a parent pi's values are stripped first — upstream
`bash.ts` semantics).
- **`<cwd>/.pi/mcp.json`** — project MCP servers merged into the
  agent-dir `mcp.json` with upstream `loadMcpConfig` semantics:
  a full project entry replaces the same-named global server; an entry
  without `command`/`url`/`type` is an override limited to
  `enabled`/`exposure`/`toolExposure` (the global rest, including
  credentials, is kept); `auth` on a project `url` server and
  `-`/`_`-conflicting namespaces are rejected; top-level
  `autoEnableCodemode` overrides the global. Rejected entries are
  logged and skipped; the session keeps the valid servers. Since E3S3 the
  merged config is **hosted by the core**, which since E3S5 is the only
  MCP connector (the sidecar hosts no MCP servers; `oauth`/`auth` servers
  are skipped with a warning — D13/D17).

For **untrusted** projects neither file is read at all (zero effect —
the earlier documented non-goals for project `.pi/` config are now
delivered behind the gate).

### Sessions

Session files use the **upstream JSONL v3 format** (header +
`id`/`parentId` entry tree; `message`, `session_info`, `custom`,
`thinking_level_change`, `model_change` entries), so pi-rust sessions open in
pi and pi sessions load in pi-rust — proven by a test that feeds a
pi-rust-written file to the original `SessionManager`. Default location:
`<agentDir>/sessions/<encoded-cwd>/<ISO>_<id>.jsonl` (upstream layout).
- `--session-file <path>` — explicit location
- `--resume <file|id>` — continue an existing session (same id)
- `--fork <file|id>` — new session with `parentSession` = old id
- `--list-sessions` — NDJSON listing (id, name, cwd, updated, entries)

### Credentials (M2 + M3)

Provider keys resolve in the verified upstream order: `auth.json` stored
credential (literal or `${ENV}` reference) → ambient env var
(`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, ...) → typed error naming the env var.
Key material never appears in logs or error text.

Validated end-to-end (unmodified upstream examples, `tests/extension_bridge.rs`):
`hello`, `with-deps` (npm deps), `permission-gate`, `claude-rules`,
`plan-mode`, `prompt-customizer` + the degraded sidecar-crash path.

### Provider plugins (M15, WP-1501)

A provider can be a **plugin**: a Rust cdylib the core loads at startup and
streams through in-process — no sidecar, no Node. Contract:
[`docs/provider-plugin-abi.md`](docs/provider-plugin-abi.md) (ABI v1: entry
symbol `pi_provider_plugin_init`, a 9-slot C vtable, JSON payloads,
`{"error": "..."}` convention).

- **Discovery:** `<exe dir>/providers/` (bundled) then `<agentDir>/providers/`
  (default `~/.pi/agent/providers/`) — same provider name: the user dir
  wins (logged). A failing plugin file is a typed log line; the run
  continues.
- **Usage:** plugin models are selectable exactly like built-ins
  (`--provider sample-compat --model bundled-model`, TUI picker,
  `settings.json`).
- **Login:** `pi-rust auth login sample-compat --no-browser` — the core
  drives the plugin's handshake (prints the sign-in URL, polls) and stores
  the returned credential in `auth.json`; the plugin never touches the
  credential store.
- **Trust (v0):** plugins run in-process with the same trust level as
  compiled-in builtins (your own dirs) — no sandbox.
- **The four oauth builtins ship as plugins (E4S2):**
  `plugins/radius/`, `plugins/github-copilot/`, `plugins/xai/`,
  `plugins/meta/` — the `plugins/` cargo workspace (the normal root
  `cargo build` never compiles them; the e2e `tests/provider_oauth_plugins.rs`
  builds them on demand and ships them next to the test binary, the
  `<exe dir>/providers/` layout a release uses — the release pipeline
  builds them per target and bundles them in the tarball's `providers/`
  dir; the musl target ships none until E4S4 — a static musl binary cannot dlopen,
  so the plugins could never load there; D18 answered (a): the musl core will be
  built dynamically and the plugins bundled for musl (E4S4)). They implement the pinned
  upstream's provider logic: **xai** (device-code login, OpenAI-responses
  wire), **meta** (device-code login + the Muse Code key-mint — the minted
  key ≈24 h is the access token, the identity token is the refresh
  material; OpenAI-responses wire), **radius** (gateway device-code login,
  pi-messages wire; the upstream browser/PKCE login is not ported — device
  flow only), **github-copilot** (GitHub device-code → copilot token
  exchange → model catalog fetch → policy enable; one of three wire APIs
  per model — OpenAI-responses / OpenAI-completions / Anthropic-messages).
  Logins are core-driven over the same ABI (`auth login <p> --no-browser`
  prints the device code — the pending payload's `code` field, E4S2);
  expiry uses the stored RAW `expires` and the core's 5-minute validity
  margin, and an expired credential refreshes through the plugin (ABI
  refresh request) with rotated write-back to `auth.json`.
- **Reference plugin:** `plugin-samples/openai-compat/` (crate
  `pi-sample-compat`, provider `sample-compat`) — a standalone crate (the
  normal `cargo build` never compiles it); the e2e builds it on demand:
  `cargo build --manifest-path plugin-samples/openai-compat/Cargo.toml`.

### CLI

The full flag reference is [`docs/cli-reference.md`](docs/cli-reference.md)
— **diff-tested**: `tests/cli_help.rs` fails if `pi-rust --help` drifts from
the doc. Quick view:

```sh
pi-rust [options]                      # TTY + no one-shot flags = interactive TUI
        --extension-dir <path>         # repeatable
        [--agent-dir <path>]           # default: $PI_CODING_AGENT_DIR or ~/.pi/agent
        [--isolated]                   # fresh temp agent dir (hermetic runs)
        --scenario <s> | --prompt <t> | --template <name> [args...]
        [--image <path>...]            # png/jpeg/gif/webp, needs --prompt/--template
        [--provider <id>] [--model <id>]
        [--command <name> [args...]]   # repeatable; after ready, before the runs
        [--session-file <p>] [--resume <file|id>] [--fork <file|id>] [--list-sessions]
        [-p | --print] | --mode text|json|rpc
        [--approve | --no-approve]     # project trust override for this run
        [--print-usage] [--bench]
        [-h | --help]
```

Env: `PI_CODING_AGENT_DIR` (agent dir, upstream name), `PI_RUST_SIDECAR`
(sidecar entry override), `PI_RUST_NODE` (node binary). Exit codes:
`0` clean · `1` fatal · `2` model-script/shutdown failure · `3` degraded.

### Interactive TUI (M6, WP-601)

Run `pi-rust` without `--scenario`/`--prompt`/`--list-sessions` on a TTY to
get the interactive terminal UI (ratatui + crossterm): a transcript pane,
a multi-line editor pane (bracketed paste, history with up/down, word-wise
deleting, cursor movement), and a status bar (model, cwd, session, titles
set by extensions, and — per turn — the upstream footer usage stats:
`↑input ↓output RcacheRead WcacheWrite`, `CH%`, `$cost` and the context
usage `ctx 38k/200k · 19%`, compaction-aware; the fake model shows `ctx
0/0`, E5S20). Type a message and press Enter to send it (shift+Enter
or ctrl+j inserts a newline; `ctrl+w`/`alt+Backspace` delete a word
backward, `alt+d` forward, `ctrl+u`/`ctrl+k` to line start/end — upstream
default bindings, rebindable in WP-606). `ctrl+d` (empty editor) or
`ctrl+c` twice exits (upstream key semantics). In TUI mode the
sidecar's stderr and the core's own diagnostic lines go to
`<agentDir>/tui-stderr.log` so they cannot corrupt the screen. The headless
NDJSON-on-stdout contract is unchanged for scenario/prompt runs.

#### Advanced terminal features (E5S10, WP13)

The upstream terminal-feature set, emit-only where the terminal decides
(the documented v0 degrade path — a non-supporting terminal ignores the
sequences): mouse capture with **scroll-wheel scrolling** (3 lines per
notch, clamped to the render) and **rectangle selection with
copy-on-select** — release writes the selected cells to the clipboard via
**OSC 52** (`\x1b]52;c;<base64>\x07`; terminals without clipboard
passthrough ignore it). **Inline images**: `--image` attachments and
read-tool image results render via the **kitty** / **iterm2** protocols
on terminals that speak them (capability detection mirrors upstream
`terminal-image.ts` — `KITTY_WINDOW_ID`/`TERM_PROGRAM`/`ITERM_SESSION_ID`
et al., with the upstream `PI_IMAGE_PROTOCOL` / `PI_HYPERLINKS` overrides);
every other terminal keeps the existing note-line fallback. **OSC 8
hyperlinks**: URLs and absolute paths in the transcript become clickable
(where the terminal forwards OSC 8 — upstream's conservative detection;
the frame stream is wrapped by a transparent filter writer — a token
split across frames by the frame-tail resets is not linked). **Truecolor**:
the v0 theme set renders as 24-bit color. **External editor**: `ctrl+g`
(`app.editor.external`) opens the editor's text in `$VISUAL`/`$EDITOR`
(a temp file, 0600; the edited content replaces the input — multi-line
round-trips; no editor configured is the upstream notice). **File
autocomplete**: Tab (`tui.input.tab`) completes the path token under the
cursor from its directory; repeated Tabs cycle the candidates. The
`● working` indicator gains the upstream **OSC 7501 program status**
(working → done/error per turn). The pi-rust TUI stays fullscreen-only
(the upstream `--tui-mode regular` divergence is unchanged; upstream has
no fullscreen toggle keybinding).

#### Extension dialogs in the TUI (M6, WP-604)

When an extension asks the human for input (`ctx.ui.select`, `ctx.ui.confirm`,
`ctx.ui.input`, `ctx.ui.editor`), the TUI renders the dialog over the
transcript and the answer flows back over the unchanged bridge protocol
(`extension_ui_response`). Key handling: select — `↑`/`↓` + Enter, Esc
cancels; confirm — `y`/`n` (Enter = yes, Esc cancels); input/editor —
type + Enter, Esc cancels. Timeouts keep the sidecar-side semantics
(upstream defaults: select/input/editor → undefined, confirm → false).
Fire-and-forget UI methods render too: `notify` becomes a transcript line,
`setStatus`/`setTitle` show in the status bar, `set_editor_text` fills the
input. Headless/no-TTY runs keep answering with the upstream defaults.
The `editor` dialog reuses the editor pane itself: the prefilled text opens
in the pane, Enter answers with the pane text, Esc cancels (WP-605).

#### Keybindings (M6, WP-606)

The TUI loads the upstream keybinding schema and golden defaults (the
pinned upstream `TUI_KEYBINDINGS` + `APP_KEYBINDINGS`, 90 actions). User
bindings live in `<agentDir>/keybindings.json` (upstream path), e.g.
`{"tui.input.newLine": "ctrl+m"}` or `"enter"` / `["enter", "ctrl+m"]`
(legacy flat names like `"submit"` migrate automatically). User bindings
replace the defaults of the bound action (an empty list unbinds it); two
user bindings on the same key are reported as a conflict (upstream
semantics — default collisions are not). An invalid action or key is an
error that lists the valid actions; the TUI then starts on the defaults
and shows the error in the status bar. In v0 the wired actions are the
editor/input/select/app core keys; picker and theme actions resolve and
are configurable now and get wired by their feature WPs.

#### Themes (M6, WP-607)

The TUI renders with the pinned upstream theme system: the built-in
`dark` and `light` themes (copied from the pinned upstream
`modes/interactive/theme/*.json`), the upstream token table (text, muted,
accent, mdHeading, mdCode, mdLink, ...), and the upstream color grammar
(`#hex`, `okhsl(...)`, `oklch(...)` — the OKLab/OKHSL→sRGB conversion is
ported from the pinned upstream `oklab.ts` and pinned against golden RGB
vectors generated from the upstream code itself). Custom themes are JSON
files in `<agentDir>/themes/` (upstream path), partial themes falling back
per token to the built-in defaults.

Select a theme with the `theme` entry in `<agentDir>/settings.json`
(`"light"`, or `"light/dark"` for the upstream auto pair — v0 takes the
dark side) or switch at runtime with the built-in command
`/theme <name>`; `pi.setTheme` from extensions (`ctx.ui.setTheme`) works
the same way in TUI mode. An unknown theme name is an error that lists
the available themes; the current theme stays and the error shows in the
status bar.

#### Slash commands (M6, WP-608)

Typing `/` in the editor opens the command menu (up to 8 rows, the
`tui.select.*` keys navigate, Enter completes the name, a second Enter
submits). The menu lists the upstream built-in command set at the pinned
commit, the discovered prompt templates (WP-307) and the extension
`registerCommand` commands (M1); an extension command whose name
conflicts with a built-in is skipped (the built-in wins, upstream
semantics).

Wired in v0: `/theme <name>` (WP-607), `/thinking <level>` (E5S2 — the
level reaches the provider wire), `/model <provider/model>` (argument)
and `/model` (picker, WP-609), `/resume` (session picker, WP-609),
`/compact [instructions]` (E5S5 slice 1 — runs the existing compaction
path on demand, outcome in the transcript), the in-session lifecycle
(E5S5 slice 2: `/new`, `/name <name>` — rename, `/fork` — fork from a
user message, `/clone`, `/tree` — branch navigation, also double-Esc
with an empty editor — and `/session` — the upstream
`get_session_stats` info block), the session I/O (E5S5 slice 3:
`/export [path]` — the upstream `export_html`/`exportSessionToJsonl`
semantics: HTML by default (a self-contained transcript with messages,
tool calls, and the token/cost stats), JSONL for a `.jsonl` argument
(the current branch, upstream `serializeSessionBranch` shape), default
names in the cwd; `/import <path.jsonl>` — the upstream
`importFromJsonl` semantics: the file is copied into the session dir
(an existing name gets the upstream `-1`, `-2`, … suffix, never an
overwrite; a source already in the session dir is reused in place) and
becomes the active session; the load validates it (a corrupt file
fails with a typed error naming the file + the problem — the copy is
dropped, the store is unchanged) and auto-migrates legacy v1/v2 files
to v3 (the imported copy is rewritten to v3 — the upstream
`session-format.md` migration — the source file is never touched); `/share` — the upstream `shareSession` local part: the
share JSONL (branch + the `pi.share` metadata entry) + the HTML export
in a `pi-share-*` temp dir — the hosted upload (Radius/gist) is the
documented v0 gap; `/bug [description]` — the upstream `reportBug`
local part: a paste-ready report in the cwd (version, model, session
info, diagnostics, transcript) + the `pi.bug-report` session record —
the upload is the documented v0 gap), `/settings` (E5S10 — the v0
settings surface — theme, defaultProvider/Model,
defaultThinkingLevel, sessionDir, defaultTools, the compaction knobs,
shellPath, hideThinkingBlock — editable in-TUI: the menu opens over the
transcript, bool fields toggle on Enter, text/number fields open an
inline edit; the merge is written to `<agentDir>/settings.json`
(unknown keys survive) and the live effects apply — theme, thinking
blocks), `/reload` (E5S10 — re-reads keybindings, settings, skills,
prompts and themes from the agent dir, upstream semantics; a re-bound
keybinding or a changed theme applies immediately), `/hotkeys` (local
info), `/quit`,
and
every prompt template + extension
command (the bridge `command` path, M1). The remaining built-ins report
`not supported in v0`. Thinking/reasoning content streams into the TUI as
a dimmed thinking block (E5S2); `ctrl+t` (`app.thinking.toggle`) collapses
all thinking blocks into a `Thinking...` label. An unknown command is an error listing the
available ones. Command results render in the transcript (a set-model
success also updates the status bar).

#### Print / JSON output modes (M6, WP-610)

One-shot runs can select the upstream stdout variants:

- `pi-rust -p` / `--print` / `--mode text` — stdout is the final
  assistant text only (one trailing newline); the NDJSON event log is
  not written to stdout. Exit codes follow upstream print mode: `0`
  clean, `1` on any run failure (the error goes to stderr).
- `pi-rust --mode json` — stdout is the upstream-shaped
  AgentSessionEvent stream: the session header line, then
  `agent_start`, `turn_start`, `message_start` (user on prompt, then the
  assistant skeleton per turn), `message_update` (`text_delta` per
  streamed chunk, the cumulative `partial` snapshot dropped per upstream
  `toJsonEvent`), `message_end` (final assistant message with usage),
  `tool_execution_start`/`tool_execution_end` (toolCallId, toolName,
  args / result + isError), and `agent_end` (`messages`,
  `willRetry: false`). A failing run reports the failure in-stream as
  an error `message_end` and exits `1`.
- The default (no flag) keeps the pi-rust NDJSON event log on stdout
  (the M1+ core contract, exit codes `0`/`2`/`3` unchanged).
- stderr stays human-only in all modes.

### Prompt templates (M3)

#### Pickers (M6, WP-609)

`/model` (without an argument) opens the model picker over the bundled
registry (`provider/model` labels); selecting one switches the model
over the bridge (WP-406) and updates the status bar. `/resume` opens
the session picker (the shared `<agentDir>/sessions/` listing behind
`--list-sessions`); selecting a session resumes it in place (the core
keeps the same session handle — `Session::resume_from` swaps the file
and identity, the TUI transcript resets to the resumed messages). Both
pickers use the `tui.select.*` keys with a typed prefix filter (fuzzy
search is out of scope); Esc/ctrl+c cancel, an empty list renders a
placeholder.

### Prompt templates (M3)

`<agentDir>/prompts/*.md` and `<cwd>/.pi/prompts/*.md` (project wins on
name collisions). `--template <name> [args...]` expands the template into
the prompt: `$1`..`$9`, `$@`/`$ARGUMENTS`, `${N:-default}` /
`${ARGUMENTS:-default}`, one pass (ported from upstream `prompt-templates.ts`;
recorded v0 deviations in `roadmap/m3-config-and-state/wp-307-prompt-templates.md`).

### Skills (M8, WP-801)

`<agentDir>/skills/` is always scanned; `<cwd>/.pi/skills/` only for
**trusted** projects (WP-1102, D8 — the trust gate). Both are scanned for
`SKILL.md`
files (a directory containing one is a skill root; otherwise direct `.md`
children of the root count too). Frontmatter `name` (falls back to the
parent directory name) and `description` are validated per the Agent Skills
spec; invalid skills are skipped with a `[core] skill: ...` warning
(stderr headless, `tui-stderr.log` in the TUI). Discovered skills are
appended to the system prompt as the upstream `<skills>` section (byte-exact
`formatSkillsForPrompt` golden), and `/skill:<name> [args]` expands to the
skill body in the TUI and in headless positional prompts (unknown skills
pass through unchanged). The model loads a skill file with the `read` tool
per the prompt hint — there is no skill activation tool. Recorded v0
deviations from upstream: `odd/tasks/m8-ecosystem.md` L2.

### RPC mode (M8, WP-802)

`--mode rpc` runs the upstream NDJSON command protocol on stdin/stdout
(the pinned upstream `modes/rpc` wire contract, verified line-for-line by a
live protocol diff against the upstream CLI,
`tests/fixtures/rpc-diff.mjs`). v0 commands: `prompt` (with
`streamingBehavior: steer|followUp` queueing while a run is active),
the session lifecycle (E5S5 slice 2: `new_session`, `set_session_name`,
`fork`, `clone`, `get_tree`, `get_fork_messages`, `get_session_stats` —
upstream request/response shapes) and the session I/O (E5S5 slice 3:
`export_html` — the upstream RPC command, `outputPath` → `{path}` — plus
`export_jsonl` for the JSONL path, `import_session`, `share_session`,
`bug_report` — the local parts of the upstream TUI-only commands; the
hosted share/bug upload is the documented v0 gap); every other command
type answers
`{success:false, error:"Unknown command: <type>"}` until a later WP adds it.
The event stream carries the full upstream `AgentEvent` set: `agent_start`,
`turn_start/end`, `message_start/end` for system/user/assistant/toolResult
messages (wire shapes with epoch-ms timestamps, usage/cost,
`rawStopReason`), streaming `message_update` (`text_start/delta/end`,
`toolcall_start/delta/end`), `tool_execution_start/update/end`, and
`agent_end` + `agent_settled` (the client idle gate). The upstream
`RpcClient` drives pi-rust unmodified
(`tests/rpc.rs::wp802_upstream_rpc_client_drives`). Recorded v0 deviations:
`odd/tasks/m8-ecosystem.md` L4/L5 (pre-queue disposition, follow-up queue
instead of mid-turn steering, `images` accepted but unmapped, remaining
commands pending).

### In-process embedding SDK (E5S14)

Programs embed an agent session **in-process** — no spawned process, no
RPC: `pi_rust::sdk` (the lib target of the `pi-rust` crate) mirrors the
upstream `createAgentSession` surface in Rust terms: session create/resume,
prompt/steer/abort, model + thinking-level selection, in-process tool
registration (upstream `customTools`), a typed event stream mirroring the
RPC wire shapes, and session export. The SDK is a thin layer over the same
core the CLI drives (the RPC transport is unchanged — the SDK is its
in-process counterpart). Documented in [`docs/sdk.md`](docs/sdk.md) with a
runnable example that is a real test: `sdk-e2e/tests/sdk_e2e.rs` — an
external crate driving full sessions in-process without spawning the
binary (matrix: [`docs/tests/sdk_e2e.md`](docs/tests/sdk_e2e.md)).

### Scenario format

```json
{
  "user_messages": ["first user message", "second user message"],
  "model_scripts": [
    [
      { "tool_call": { "name": "bash", "input": { "command": "echo hi" } } },
      { "tool_call": { "name": "hello", "input": { "name": "bridge" } } },
      { "text": "final assistant text" }
    ],
    [ { "text": "second message reply" } ]
  ]
}
```

`model_scripts[i]` is the scripted output of the fake model for
`user_messages[i]` (consecutive `tool_call` entries form one multi-call turn).
Unknown tool names abort the run (exit 2) — that is a test assertion signal.

### Real model providers

Every provider below speaks its **native upstream wire** (mirrored from the
pinned upstream `packages/ai` at `64a15f4`), streams over HTTP, and is tested
against local mock servers (no live APIs). The conversation sent is the full
transcript (system prompt incl. extension additions, user/assistant/tool
results), so extensions with tools work unchanged against real models.

| Provider | Wire | Credential env | Extra env |
|---|---|---|---|
| `anthropic` | `messages` SSE (`content_block_*`, `tool_use`) | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL` |
| `openai` | `chat/completions` SSE | `OPENAI_API_KEY` | `OPENAI_BASE_URL` |
| `groq` `cerebras` `deepseek` `together` `huggingface` `openrouter` | `chat/completions` SSE (upstream defaults per family) | `<PROVIDER>_API_KEY` | `<PROVIDER>_BASE_URL` |
| `ant-ling` `baseten` `moonshotai` `moonshotai-cn` `nvidia` `qwen-token-plan` `qwen-token-plan-cn` `qwen-token-plan-individual` `qwen-token-plan-individual-cn` `xiaomi` `xiaomi-token-plan-ams` `xiaomi-token-plan-cn` `xiaomi-token-plan-sgp` `zai` `zai-coding-cn` | `chat/completions` SSE (base URLs from the frozen catalog — E5S6 slice a) | `auth.json` api_key (plus ambient `ZAI_API_KEY` for `zai`/`zai-coding-cn`) | `<PROVIDER>_BASE_URL` |
| `minimax` `minimax-cn` | `messages` SSE (Anthropic-compatible endpoints, base URLs from the frozen catalog — E5S6 slice b) | `auth.json` api_key (plus ambient `MINIMAX_API_KEY` for `minimax`) | `MINIMAX_BASE_URL` / `MINIMAX-CN_BASE_URL` |
| `fireworks` `opencode` `opencode-go` `typesafe` `vercel-ai-gateway` | per-model wire dispatch by the frozen catalog entry: `chat/completions` SSE / `messages` SSE / `generateContent` SSE (E5S6 slice b) / `responses` SSE / `systemone` classification (E5S6 slice c) | `auth.json` api_key (plus ambient `FIREWORKS_API_KEY` for `fireworks`, `TYPESAFE_API_KEY` for `typesafe`) | `<PROVIDER>_BASE_URL` (overrides the model's catalog base URL) |
| `mistral` | `chat/completions` SSE (the Mistral conversations wire at `{base}/v1/chat/completions`, base URL from the frozen catalog — E5S6 slice c) | `auth.json` api_key (plus ambient `MISTRAL_API_KEY`) | `MISTRAL_BASE_URL` |
| `openai-codex` | `codex/responses` SSE (ChatGPT backend, base `https://chatgpt.com/backend-api` — E5S6 slice c) | `auth.json` api_key carrying a ChatGPT sign-in token (or the `pi-rust auth login openai-codex` oauth credential — refreshed core-side); ambient `OPENAI_API_KEY` as the sign-in token | `OPENAI_CODEX_BASE_URL` |
| `google` | `generateContent` SSE (text + `functionCall`) | `GEMINI_API_KEY` | `GOOGLE_BASE_URL` |
| `google-vertex` | `generateContent` SSE (API key auth) | `GEMINI_API_KEY` | `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION` |
| `azure` | `chat/completions?api-version`, `api-key` header | `AZURE_OPENAI_API_KEY` | `AZURE_OPENAI_BASE_URL` or `AZURE_OPENAI_RESOURCE_NAME`, `AZURE_OPENAI_API_VERSION`, `AZURE_OPENAI_DEPLOYMENT_NAME_MAP` |
| `cloudflare-workers-ai` | `chat/completions` at `.../accounts/<acct>/ai/v1` | `CLOUDFLARE_API_KEY` | `CLOUDFLARE_ACCOUNT_ID` |
| `cloudflare-ai-gateway` | `chat/completions` at `.../<acct>/<gw>/compat` | `CLOUDFLARE_API_KEY` | `CLOUDFLARE_ACCOUNT_ID`, `CLOUDFLARE_GATEWAY_ID` |
| `amazon-bedrock` | `converse-stream` (manual SigV4, AWS event-stream) | `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY` | `AWS_REGION` (default `us-east-1`), `AWS_SESSION_TOKEN`; `AWS_PROFILE` is a typed v0 rejection |

Default base URLs come from the upstream catalog (e.g. openai
`https://api.openai.com/v1`, google
`https://generativelanguage.googleapis.com/v1beta`).

Credentials resolve **stored first**: `<agentDir>/auth.json`
(`{"<provider>":{"type":"api_key","key":"... | ${ENV_VAR}"}}`) beats ambient
env vars (M3/WP-303, matching upstream "a stored credential owns the
provider"). Non-`api_key` credential kinds (oauth, command refs) are typed
rejections in v0.

Not supported in v0 (typed error naming the upstream wire API): `xai`
(OpenAI Responses).

Extras:

- `--image <path>` (repeatable) attaches png/jpeg/gif/webp images to the
  prompt; the model must declare image input in the bundled registry.
  OpenAI-compatible wires send `image_url` data-URL parts, Anthropic sends
  base64 image sources.
- `--print-usage` emits a cumulative `usage` event (input/output tokens,
  `costUsd` from the bundled registry) before the transcript; per-turn usage
  entries land in the session file.
- Extensions can switch models at runtime with `ctx.setModel`
  (`set_model_request` → provider + credential re-resolution →
  `model_change` session entry).

```sh
OPENAI_API_KEY=... cargo run -- --provider openai --model gpt-4o --prompt "hello"
ANTHROPIC_API_KEY=... cargo run -- --provider anthropic --model claude-sonnet-4-20250514 --prompt "hello"
```

The bridge protocol, sidecar, and scenario mode are unaffected (providers are
core-side only).

### Provider wire fidelity (E5S13): compat, retry, cache

The upstream provider compatibility machinery, per upstream
`models-configuration.md` §Compatibility and `settings.md`.

**`compat` (models.json — provider and model level):** the typed
per-model flag surface; model values override provider values per field,
provider values override the bundled catalog's per-model defaults.
Honored by the drivers:

| Flag | Wire effect |
|---|---|
| `thinkingFormat` (`openai`/`openrouter`/`deepseek`/`together`/`baseten`/`zai`/`qwen`/`chat-template`/`qwen-chat-template`/`string-thinking`/`ant-ling`) | the OpenAI-completions thinking wire variant (with `chatTemplateKwargs`/`chatTemplateArgs` `$var` entries — `thinking.enabled`/`thinking.effort`/`thinking.budget` — for the chat-template formats) |
| `supportsMidConvoSystemMessages` (default `false`) | later system messages fold into the leading system message when false; true keeps them in-conversation (the OpenAI/Anthropic/Mistral/Responses wires) |
| `cacheControlFormat: "anthropic"` | Anthropic-style `cache_control` markers on the completions wire (system, last tool, last conversation message); the Anthropic wire carries the markers by default |
| `supportsCacheControlOnTools` (Anthropic, default `true`) | `cache_control` on tool definitions (`false` — Fireworks-style — omits them) |
| `sendSessionAffinityHeaders` + `sessionAffinityFormat` (`openai`/`openai-nosession`/`openrouter`) | session-affinity headers from the session id (`session_id` + `x-client-request-id` + `x-session-affinity`, or `x-session-id`); auto-detected for OpenRouter endpoints |
| `promptCacheKeyMode` (`auto`/`enabled`/`disabled`) + `supportsLongCacheRetention` | the `prompt_cache_key` request field (the clamped session id) and `prompt_cache_retention: "24h"` / Anthropic `cache_control.ttl: "1h"` |
| `forceAdaptiveThinking` (Anthropic) | adaptive thinking (`thinking.type: adaptive` + `output_config.effort`) instead of budget-based |

Typed no-ops (the v0 wire has no counterpart): `supportsStrictMode` /
`supportsStrictTools` (upstream applies `strict` only to JSON-schema
constrained tools; v0 declares none), `supportsOpenAIGrammarTools`
(grammar-constrained tools do not exist in v0), `supportsFinishReason`
(response-side — the v0 drivers already infer stop/tool-use at stream
end), `supportsTemperature` (no Anthropic temperature producer in v0).
The remaining upstream compat fields (`supportsStore`, `maxTokensField`,
`zaiToolStream`, …) parse as data and stay with E5S7.

**`retry` (settings.json):** the upstream `retry.*` policy — it replaces
the single WP-904 retry: `enabled` (default `true`), `maxRetries`
(default `3`), `baseDelayMs` (default `2000`; the per-attempt delay is
`baseDelayMs * 2^(attempt-1)`), `maxAgentDelayMs` (default `60000`),
`provider.maxRetryDelayMs` (default `60000`, `0` = no cap — caps the
server-requested `Retry-After` delay). The retryable classes follow
upstream: 408/409/429/5xx and transport failures retry; quota/billing
exhaustion (`insufficient_quota`, "quota exceeded", …) fails fast.
`retry.provider.timeoutMs` and `retry.provider.maxRetries` parse but are
not wired in v0 (the core drivers have no provider-SDK retry layer and no
idle timeout).
Both `retry` and `cacheWarming` resolve once at startup from the MERGED
settings — the agent-dir `settings.json` plus the trusted project's
`<cwd>/.pi/settings.json` (the WP-1103 merge, project values win per
field) — and ride every driver build, startup and runtime model swaps
alike.

**`cacheWarming` (settings.json) + `promptCache` (models.json):**
`cacheWarming` (`off`/`streaming`/`idle`, default `idle`) — `off` strips
the cache machinery from the request (no cache-control markers, no
prompt-cache key/retention, no Anthropic affinity headers); the other
modes keep the caches warm on the run's requests. `promptCache`
(`{"short": <s>, "long": <s>}` — best-effort cache lifetimes in seconds
per retention tier) is models.json/catalog data for warming eligibility.
The upstream background idle-refresh scheduler (`cache-warming.ts`) is
not ported in v0. `PI_CACHE_RETENTION=long` selects the long retention
tier on the wire.

**Cache stats:** the drivers report the provider's cache usage; the
usage event (`--print-usage`, the TUI status bar's `R/W`/`CH%`, the
session file usage entries) carries `cacheRead`/`cacheWrite`.

**Stream request fields (the E4S2 known limitation, closed):**
`temperature` rides the model's `samplingParams` (models.json — merged
into every OpenAI-compatible request body, upstream semantics);
`samplingParamsByThinkingLevel` merges over it per active thinking level
(E5S7); the session id rides the session-affinity headers and
`prompt_cache_key`; `toolChoice` has no v0 producer (upstream's is
SDK-level `SimpleStreamOptions`) and stays a documented gap.

### models.json field parity + endpoint breadth (E5S7)

The full upstream `models-configuration.md` field surface (pin `64a15f4`)
is honored, and a models.json provider streams through ANY wire API the
core has a driver for — not only `openai-completions`.

**Wire APIs:** `openai-completions`, `openai-responses`,
`anthropic-messages`, `google-generative-ai`, `bedrock-converse-stream`,
`mistral-conversations`, `typesafe-system-one`. The effective api is the
model-level `api` over the provider-level one; a model-level `baseUrl`
overrides the provider's. The bedrock wire uses the env-credential seam
(`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`, `AWS_REGION`) and the
provider `baseUrl` as the endpoint; the azure/codex responses variants and
any unknown api are typed rejections.

**Fields:** provider/model `headers` (values resolve like `apiKey` —
`$ENV_VAR` interpolation; `!command` is a typed rejection, D12; the chain
is model < provider < `modelOverrides` < definition per key), `authHeader`
(the resolved key rides as `Authorization: Bearer`; the driver's default
auth yields to an explicit Authorization header; typed rejection on the
SigV4 bedrock wire), `oauth` (upstream only `"radius"`, requires
`baseUrl` — load-validated; the core has no radius login, so a models.json
provider with `oauth` is a typed rejection at driver build),
`inputLimits` (`maxRequestBytes` + `images.maxPerMessage`/`maxPerRequest`
enforced at the request seam as typed errors — catalog entries carry them
too; the `images.resize` profile parses as data — enforcement needs an
image codec, no std-first dependency exists yet), `cost.tiers` (the
highest matching `inputTokensAbove` threshold — request-wide input =
input + cache tokens — prices the full request, upstream `calculateCost`),
`modelOverrides` (the topmost user-config layer over the effective
registry: object fields merge field by field, others replace, unknown ids
ignored), `samplingParamsByThinkingLevel` (per-level params merge over
`samplingParams` on the OpenAI-compatible wires), plus the load-time
upstream validations (api at provider or model level, positive
`contextWindow`/`maxTokens`, text|image modalities, a provider must carry
at least one meaningful field). `compat`, `promptCache` and
`samplingParams` (E5S13/E5S2) keep being honored unchanged.

Test matrix: [`docs/tests/e5s7_models_json_parity.md`](docs/tests/e5s7_models_json_parity.md).

### Output contract

- **stdout**: machine-readable NDJSON event log — `user_input`, `decision`
  (request + response per decision event), `tool_execution` (final input,
  `blocked`, result summary), `model_output`, `command`, `extension_error`,
  `extension_ui_request`, turn boundaries, and a final `transcript` line with
  the full session.
- **stderr**: human progress + sidecar logs.
- **Exit codes**: `0` clean · `1` fatal (startup/config) · `2` model-script
  or shutdown failure · `3` degraded (sidecar crashed mid-run; built-ins kept
  working, no respawn — protocol: degraded is terminal).

The session file is in the **upstream JSONL v3 format** (see "Sessions"
above) — pi-rust sessions open in pi and vice versa.

## Releases

Releases are cut by [release-please](https://github.com/google-github-actions/release-please) (`.github/release-please-config.json`): conventional commits on `main` open a release PR that bumps the root `Cargo.toml` version and writes the next `CHANGELOG.md` section. Merging that PR is the only manual step — the rest is automatic:

1. release-please creates no tag and no release itself (`skip-github-release: true` in `.github/workflows/release-please.yml`), so the `cut-tag` job of that workflow tags the version from `.release-please-manifest.json`, pushes the tag, and dispatches `release.yml` explicitly — a push made from inside a workflow never fires the `push: tags` event (GitHub's self-trigger suppression, regardless of which token signs it; the 90 s poll before the dispatch is insurance in case that changes). The pipeline acts as the dedicated `pi-rust-releaser` app rather than as `github-actions[bot]` because in this public repo, runs triggered by `github-actions[bot]` events queue for manual admin approval while app-created events do not — so merging the release PR stays the only manual step.
2. `.github/workflows/release.yml` builds the per-architecture artifacts and creates the GitHub release with all assets in one shot. Release notes come from a checked-in `RELEASE_NOTES.md` when present, otherwise from the commit list (v1.0.0 and earlier have hand-written notes).

Why one shot: the repo setting "immutable release assets" is permanently ON, so the release must be created with its assets in a single call — an immutable release can never receive an upload, and a tag ever used by an immutable release can never be reused. Manual fallback: trigger `release.yml` via `workflow_dispatch` (tag input, e.g. `v1.2.2`) — a release that already has assets is re-uploaded, an asset-less release is a hard error (delete the release object; the tag stays; re-run).

The `pi-ext` crate keeps its own version (not yet published) and the `sidecar` package is private — neither is bumped by the release PR.

## Repository layout

```
src/            Rust core (transport, client, model, provider, tools, session, agent, cli, tui)
pi-ext/         public Rust extension framework crate (M12, ADR 0003)
sidecar/        Node sidecar (protocol server, API shim, dialogs, session view, smoke)
tests/          e2e integration tests (spawn core + sidecar + unmodified extensions)
tests/fixtures/ test-only fixture extensions (clearly marked; not upstream code)
docs/           bridge-protocol.md (protocol contract), cli-reference.md (diff-tested CLI reference), rpc.md (the full `--mode rpc` command surface), sdk.md (the in-process embedding SDK surface), parity/ (upstream parity audits)
benches/        baseline.json — perf baseline for the CI bench job (WP-905; the Rust-peer `rust_peer_bridge_events_per_sec` metric is WP-1211)
odd/tasks/      feature spec + task log per milestone (S#/L# entries)
upstream/       earendil-works/pi @ 64a15f4 (gitignored reference clone)
```

## Troubleshooting

- **`sidecar not found`** — the binary was run from a tree without
  `sidecar/index.mjs` (release tarballs include it). From source: run from
  the repo root or set `PI_RUST_SIDECAR`.
- **Sidecar starts, then `Cannot find module '@earendil-works/...'`** —
  upstream is not built. Run the "From source" steps 1 (`npm ci` +
  `npm run build` in `upstream/`). Release tarballs ship the built tree.
- **`node: command not found` / sidecar crash on start** — Node ≥ 22.19 is
  required (the sidecar is a regular Node process). Set `PI_RUST_NODE` to
  an explicit binary if your node is not on PATH.
- **TUI garbled on start / screen corruption** — you are inside a nested
  terminal that dropped the raw-mode restore; reopen the shell. In TUI mode
  sidecar/core diagnostics go to `<agentDir>/tui-stderr.log` (by design, so
  they cannot corrupt the screen).
- **`agent dir ... permission denied`** — pi-rust creates the agent dir
  `0700` when it does not exist (WP-906; it holds `auth.json` + sessions).
  A pre-existing dir keeps its mode — fix it with `chmod 700 ~/.pi/agent`.
- **Provider errors** (WP-904): `401/403` → check the key for that provider
  (no retry is attempted); `429` → one automatic retry honoring
  `Retry-After`; `5xx`/network → one automatic retry, then a clean typed
  error. Error text is redacted: provider name + status + clipped body,
  never the key or the URL.
- **Bench/regression noise in CI** — the CI `bench` job compares against
  `benches/baseline.json` with a per-metric band (timing/throughput 20%,
  idle RSS 50% — shared runners jitter RSS ±1.5 MB); two runs — the sidecar
  bench and the Rust-peer bench (the `--bench` loop re-pointed at a Rust
  extension peer, WP-1211), each 3 samples, compared by per-metric median;
  refresh the baseline (re-run + commit) on toolchain bumps or new
  hardware, not on every flake.

## Roadmap status

M1–M11 delivered and merged: bridge PoC, config/state, model ecosystem,
built-in tools, interactive TUI, extension completeness (providers, MCP,
compaction, shortcuts), ecosystem (skills, RPC, print modes), hardening
& release, v0.1 + ecosystem & platform (pin refresh, tool-search/codemode/
llama, ui.custom pane, oauth, Windows, TUI parity, v0.2.1), v1 project
trust & sealing (pin refresh, project trust model, project `.pi/`
config under the gate, v1.0.0 sealing — what v1 freezes is documented in
[`docs/stability-contract.md`](docs/stability-contract.md)). Full
per-milestone WP lists: [`roadmap/README.md`](roadmap/README.md).

Not in v1.0 (next-milestone backlog): the full `ctx.ui.custom`
component model (the descriptor subset shipped in v0.2.1), non-`api_key`/
oauth credential kinds (command refs — typed rejection), ARM64 Windows
(revisit with demand), upstream internal/experimental packages
(`chord`, `codemode`, `durable`, `evals`, `telemetry`), pixel-perfect TUI
parity (functional parity is the bar), multi-agent orchestration beyond
pi's own model. Delivered during v0: `ctx.ui.custom` (WP-1006,
descriptor subset), oauth credential kinds (WP-1007), Windows x86_64
(WP-1008).
