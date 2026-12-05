# Usability gap audit — pi-rust v1.4.2 vs daily use (2026-12-03)

> **Mandate:** the static feature-area parity audit (2026-11-28,
> [audit-2026-11-v1.3.1.md](audit-2026-11-v1.3.1.md)) already inventory-
> tracked pi-rust against upstream and produced Epic E5 (E5S1–E5S14). This
> audit answers the user's observation — *"pi-rust startet, aber viel machen
> kann man damit noch nicht"* — from the **installed product** side: what
> does a user who installs v1.4.2 actually get in day-to-day use, and what is
> the shortest list of gaps between install and daily-driver usability?
> Evidence over guessing: Part A ran the real binary, Part B spot-checked the
> source. Where a gap is already tracked in [epics.md](../epics.md), the story
> ID is quoted; otherwise a proposed story is written out here (proposals
> only — epics.md was not edited at audit time; recorded in [epics.md](../epics.md)
> 2026-12-05, see [§5](#5-proposed-new-stories-recorded-in-epicsmd-2026-12-05)).

**Audited state:** pi-rust **v1.4.2** @ `6073729` (worktree branch
`docs/usability-gap-audit`), release build (`cargo build --release
--workspace`, ~4 min). Upstream behavior target: pinned clone
`earendil-works/pi @ 64a15f4` (≈ v1.5.2; `upstream/`), `npm run build` run
locally so the **live Node sidecar** was exercised (the pinned
`packages/coding-agent/dist` was built, not assumed).

**Environment:** Linux x86_64, hermetic agent dir (`PI_CODING_AGENT_DIR=/tmp/…`
per scenario — the real `~/.pi/agent` was never touched), fake provider for
model runs (no API keys), one local mock SSE endpoint for the `models.json`
stream test, one stdio MCP fixture server, PTY-driven TUI runs. Untested areas
are listed explicitly in [§4](#4-not-tested-explicitly).

**v1.4.2 delta note:** v1.4.1/v1.4.2 are release-pipeline fixes only; the
user-visible v1.4.x delta is **M12 (v1.4.0)** — the native extension platform:
`pi-ext` crate, discovery/trust, and **six upstream example extensions ported
to in-process core extensions** (`hello`, `permission-gate`, `claude-rules`,
`prompt-customizer`, `with-deps`, `plan-mode`), bundled in every release
tarball (except musl, D18) and loaded by default. This audit re-verified the
v1.3.1-era claims that M12 could have changed (system prompt, tools, CLI,
TUI dispatch, settings) and found them unchanged; M12 findings are new below.

---

## 1. What a v1.4.2 user gets today

Everything below was run, not inferred. Commands are copy-pasteable from a
checkout with `upstream/` built (README "From source"); for a release install
the binary is `~/.local/bin/pi-rust` (install.sh) with the same flags.

### 1.1 Core loop (works)

| Scenario | Command | Result |
|---|---|---|
| Non-interactive one-shot | `pi-rust --provider fake --prompt "hi"` | exit 0; NDJSON event log + final `transcript` event (non-TTY default). `-p`/`--mode text` prints the final assistant text only. |
| Interactive TUI | `pi-rust --provider fake` (on a TTY) | Alt-screen TUI: transcript (`▸ user` / assistant lines, `● working` indicator), multi-line editor (line 49), status bar line 50 = `provider/model  cwd  session-id`. Multi-turn works; `Ctrl+C` clears input, second `Ctrl+C` exits (upstream semantics, `wp605` test). |
| Slash-command menu | type `/` in the TUI | Full upstream-ordered menu (27 built-ins + templates + extension commands) with filtering; **wired**: `/theme /quit /trust /session /hotkeys /thinking /model /resume /skill:<n>` + prompt templates + extension commands; the other 18 answer `"<cmd> is not supported in v0"` (`src/tui/mod.rs:450`). |
| `/model` picker | `/model` + Enter | Catalog picker (1,800+ bundled models) **including `models.json` custom models** (verified: `mylab/lab-1`, `mylab/lab-2` listed); Enter completes the menu, second Enter submits (upstream flow). |
| `/thinking` picker | `/thinking` + Enter | Level picker opens; level is recorded, resumed with the session **and sent to the provider wire** (E5S2, PR #222; thinking content renders as a collapsible block, PR #223 — see §2, P1-3). |
| `/session` | `/session` | Prints `session: <id> \| model: <p/m> \| cwd: <path>` only — no entry count, no token stats, no context %. |
| CLI session lifecycle | `--resume <file\|id>`, `--fork <file\|id>`, `--list-sessions` | All verified: resume continues the same session id, fork creates a `parentSession`, `--list-sessions` prints NDJSON (id, name, cwd, updated, entries). |
| Built-in tools | scripted fake-model scenario (the fake model only echoes; a real model would drive the same path) | All four built-ins executed on a scratch dir: `bash` (create file), `read` (content), `write` (new file), `edit` (modify). No `grep`/`find`/`ls`/`powershell` (see P1-1). |
| Custom provider (`models.json`) | `{"providers":{"mylab":{"baseUrl":"http://127.0.0.1:8731/v1","api":"openai-completions","apiKey":"…","models":[…]}}}` in `<agentDir>/models.json` | **Core-native, Node-free**: streamed a real SSE run end-to-end (`--provider mylab --model lab-1 -p` → model-correct response). Custom models visible in the `/model` picker. Only `openai-completions` wire (other APIs = typed error, E5S7). |
| Auth | `pi-rust auth login openai --api-key` | Prompts `Enter OpenAI API key:`, stores `<agentDir>/auth.json` (upstream shape `{"openai":{"type":"api_key","key":"…"}}`). Account logins for kimi-coding (core) + radius/github-copilot/xai/meta (provider plugins) are core-driven; all other providers run the unmodified upstream terminal flow in a Node helper. |
| MCP (core client) | `<agentDir>/mcp.json` with a stdio server | Verified end-to-end: server spawned, `mcp__fixture__add` declared to the model and invoked, result `sum=42.0` in the transcript. No `pi mcp` CLI, no `/mcp`, no OAuth servers, no resource tools (P1-5). |
| Project trust | run in an untrusted project | Trust gate active (M11): untrusted `<cwd>/.pi/` has zero effect; `/trust` persists decisions. |
| TS extension compat | `--extension-dir upstream/…/examples/extensions/hello.ts` | Unmodified upstream example loads via the sidecar (`ready: 4 extensions, 3 tools, 1 commands` — the 3 built-ins + hello.ts). Node still required for this path. |

### 1.2 M12 (v1.4.0) — what the bundled core extensions actually do

In the **release layout** the six ported extensions are always loaded
(`<exe dir>/core-ext/`, manifest-verified; reproduced by staging the built
cdylibs and pointing `PI_RUST_CORE_EXT_DIR` at them — from a source tree the
dev `core-ext/` dirs carry no packed libraries and load nothing, by design):

| Extension | User-visible effect (verified) |
|---|---|
| `permission-gate` | **Active safety gate on the `bash` tool**: dangerous patterns (`rm -rf …`, `sudo`, `chmod/chown … 777`) are blocked headless (`"Blocked by extension: Dangerous command blocked (no UI for confirmation)"`, file untouched) and prompt a Yes/No dialog in the TUI. |
| `plan-mode` | `/plan` + `/todos` commands (appear in the `/` menu), `--plan` flag, `Ctrl+Alt+P`; verified toggle: `ℹ Plan mode enabled. Built-in write tools disabled.` + `⏸ plan` in the status bar. |
| `prompt-customizer` | Adds a `<tool_guidance>` section to the system prompt every turn (read/edit/write/bash usage rules). Verified in the `before_agent_start`/`context_with_system` events. |
| `claude-rules` | Lists `<cwd>/.claude/rules/*.md` in the system prompt (`## Project Rules` section). Verified with a fixture rules dir. (Note: `.claude/rules/` only — not `CLAUDE.md` itself.) |
| `hello`, `with-deps` | Register tools (`hello`, `parse_duration`) available to the model. Demo value. |

**Two M12 behaviors a user will notice (new in this audit):**

1. **Rust-only sidecar-skip (documented, but a release-default consequence).**
   When no TS extension is discovered and Rust-native work exists (packed
   `core-ext/` or Rust peers), **the Node sidecar is not started**
   (`src/cli.rs:813-821`, docs: [core-extension-abi.md §Rust-only
   sidecar-skip rule](../core-extension-abi.md)). Since every non-musl release
   bundles `core-ext/`, a release user **without any TS extension** runs
   Node-free **and loses the three js/ts built-ins — codemode, llama,
   tool-search** (upstream ships them unconditionally). They come back as soon
   as one TS extension is present. (Tracked — §2 P1-6; E5S15–E5S17.)
2. **Startup log lines leak before the TUI takes the screen.** In TUI runs
   with core-exts loaded, six `[pi-ext] core extension ready: …` lines print
   to the terminal *before* the alt-screen is entered (TUI diagnostics go to
   the agent-dir log file, but these early `[pi-ext]` lines don't). Cosmetic
   (UNTRACKED, P2-8).

---

## 2. Gaps standing between install and daily use

Ranked by user impact. **P0** = blocks day-to-day use; **P1** = serious
degradation of the daily loop; **P2** = nice-to-have. Evidence paths:
`R =` this repo @ `6073729`, `U =` `upstream/` @ `64a15f4`
(`packages/coding-agent`). "Tracked" = existing E5 story ID from
[epics.md](../epics.md).

### P0

#### P0-1 — A fresh install boots into the `fake` echo model with no onboarding
- **Symptom:** first run after `install.sh` with no `settings.json`/`auth.json`:
  the TUI status bar reads `fake/fake`; whatever the user types, the agent
  *echoes it back*. No first-run setup, no login prompt, no "configure a
  provider" guidance — the only hint is the README. The user's report
  ("startet, aber viel machen kann man damit noch nicht") is literally this.
  A **migrating pi user is not affected** (pi-rust reads the same
  `~/.pi/agent`: settings/auth/models/sessions carry over) — fresh installs are.
- **Evidence:** `R/src/provider/mod.rs:55-61` (provider default = `fake` when
  settings have none); verified: hermetic fresh agent dir, no flags → TUI shows
  `fake/fake`. `R/src/tui/` has no first-time-setup or login component
  (grep: none).
- **Upstream counterpart:** `U/src/modes/interactive/components/first-time-setup.ts`
  (first-run dialog), `login-dialog.ts`, `model-selector.ts`;
  `U/docs/quickstart.md`.
- **Tracking:** **fixed — E5S18 (PR #221)**: fresh DEFAULT-agent-dir installs no longer silently boot into `fake` — the interactive start shows a first-run wizard (theme → provider `auth login` hint / explicit fake / skip, writing `settings.json` to end the gate), and a fresh non-interactive run without `--provider`/`defaultProvider` fails with a typed, actionable error naming `auth login` / `settings.json` / `--provider`. Divergences from upstream `first-time-setup.ts`: no "system" theme (v0 themes are dark/light), no analytics step, the provider step points at the `auth login` subcommand; the upstream official-distribution/`PI_EXPERIMENTAL` gate is replaced by the always-on fresh default-dir gate. Hermetic agent dirs (`--agent-dir`/`PI_CODING_AGENT_DIR`/`--isolated`) and migrating installs (either file present) are unaffected.

#### P0-2 — System prompt is a one-line placeholder; no context-file discovery
- **Symptom:** every real session runs with the base prompt
  `"You are pi-rust, a minimal Rust agent core for the extension-bridge PoC.
  Use the provided tools."` — no upstream preamble/`<tools>`/`<rules>`
  sections, no `AGENTS.md`/`CLAUDE.md`/`AGENTS.override.md` discovery, no
  `.pi/SYSTEM.md`/`APPEND_SYSTEM.md`. The model doesn't know the project's
  conventions or even most tool-usage guidance. v1.4.2 nuance: the bundled
  `prompt-customizer` core-ext now adds a small `tool_guidance` section
  (verified in the wire events), and `claude-rules` lists
  `.claude/rules/*.md` — but both are the *example ports'* behavior, not the
  upstream prompt, and neither discovers `AGENTS.md`/`CLAUDE.md`.
- **Evidence:** `R/src/agent.rs:14` (`BASE_SYSTEM_PROMPT`, unchanged since the
  Nov audit); no `AGENTS.md`/`CLAUDE.md` match anywhere in `R/src/`; verified
  via the headless `before_agent_start` decision dump.
- **Upstream counterpart:** `U/src/core/system-prompt.ts` (`buildSystemPrompt`),
  `U/src/core/resource-loader.ts`, `U/docs/configuration.md` (context-file
  table, ancestor walk, `AGENTS.override.md`).
- **Tracking:** **tracked — E5S1** (acceptance already covers the prompt
  shape + context discovery).

#### P0-3 — 24 of 43 bundled catalog providers are unreachable
- **Symptom:** selecting e.g. `mistral`, `zai`, `xiaomi`, `openai-codex`,
  `nvidia`, `fireworks`, `opencode`, `qwen-token-plan*` → typed
  `not_supported_v0`/`unknown provider` error at provider build. Any user
  whose daily provider is in that set cannot use pi-rust at all. Reachable
  today: 15 core drivers (anthropic, openai + openai-compat family, google,
  google-vertex, azure, bedrock, kimi-coding, cloudflare ×2) + 4 provider
  plugins (radius, github-copilot, xai, meta) = 19/43. No provider change
  landed in v1.3.2→v1.4.2, so the Nov audit's count stands.
- **Evidence:** `R/src/provider/mod.rs:230` (typed error listing the 16
  accepted drivers); Nov audit §2 #24; `R/src/provider/mod.rs:774-796`
  (unreachable set).
- **Upstream counterpart:** all 43 built-in providers stream in pi
  (`U/packages/ai/src/providers/`).
- **Tracking:** **tracked — E5S6** (D19: all 43 eventually).

### P1

#### P1-1 — Built-in tools: 4 of 8, and no tool selection
- **Symptom:** no `grep`, `find`, `ls`, `powershell` — a daily coding session
  makes the model shell out `bash` with grep/find for every search (slower, less robust, eats context); no `--tools/--exclude-tools/--no-builtin-tools/
  --no-tools` and `defaultTools` is parsed but **inert** (no consumer outside
  `config.rs` — re-verified v1.4.2).
- **Evidence:** `R/src/tools.rs:12-24` (schemas: bash/read/write/edit only;
  `is_builtin` the same four); `R/src/config.rs:26` (`default_tools`
  declared, zero other references in `src/`).
- **Upstream counterpart:** `U/src/core/tools/{grep,find,ls,powershell}.ts`;
  `U/docs/cli.md` §Tools.
- **Tracking:** **fixed — E5S4 (PR #220)**: the four tools (grep via
  ripgrep, find via fd, ls, Windows powershell) with upstream
  schemas/behavior; tool selection — `defaultTools` (replacement +
  `+name`/`-name` modifiers, upstream array form), `--tools`/`-t` (allowlist
  or modifiers), `--exclude-tools`/`-xt` (name/`*` patterns),
  `--no-builtin-tools`/`-nbt`, `--no-tools`/`-nt` — with the e2e
  (a `--no-tools` run exposes no built-ins). Divergences: no
  `ensureTool` auto-download (`rg`/`fd` must be on PATH); no Windows
  `minimatch` fallback for old fd.

#### P1-2 — In-session session management and session output: absent
- **Symptom:** no `/new`, `/tree` (+ double-Esc), `/fork`, `/clone`, `/name`,
  `/import`, `/export` (HTML/JSONL), `/share`, `/bug`, session stats, no
  manual `/compact`. The TUI menu lists all of them (verbatim upstream list)
  and answers "not supported in v0". CLI-side `--resume/--fork/--list-sessions`
  work (§1.1), so the daily *resume* loop is covered — but users can't create
  a fresh session, branch/navigate, name, or export from the product, and
  `/session` prints only id/model/cwd (no stats).
- **Evidence:** `R/src/tui/commands.rs:46-83` (the 27-command upstream-ordered
  list); `R/src/tui/mod.rs:297-455` (dispatch; fall-through at 450);
  verified TUI: `/session` output, `/new` → "not supported in v0".
- **Upstream counterpart:** `U/src/modes/interactive/interactive-mode.ts`
  (slash-command implementations), `U/docs/slash-commands.md`,
  `U/docs/session-format.md` (branch tree, labels).
- **Tracking:** **tracked — E5S5** — `/compact` folded into E5S5's acceptance
  2026-12-05 (proposal 2.B; auto-compaction exists, the manual trigger ships
  with the story).

#### P1-3 — Thinking levels have no provider-side effect, and thinking is not displayed
- **Symptom:** `/thinking <level>`, the extension API and session entries all
  work (level is recorded and resumed), but **no driver sends any
  thinking/reasoning wire parameter** (no `reasoning_effort`, no anthropic
  `thinking` blocks, no budgets/maps) — so reasoning models don't actually
  think more or less — and the TUI has **no thinking rendering** (no
  collapsible thinking block; the event path only carries text deltas).
- **Evidence:** no `thinking` content handling in
  `R/src/provider/{anthropic,openai,google,bedrock}.rs`; no thinking render
  path in `R/src/tui/mod.rs` (grep: only the `/thinking` command);
  `R/src/agent.rs:964-973` (text-only `model_delta`); Nov audit §2 #20.
- **Upstream counterpart:** `U/docs/models.md` (7 levels, budgets,
  `thinkingLevelMap`), thinking blocks in `U/packages/ai`, collapsible
  thinking display in the interactive mode.
- **Status: fixed** (E5S2, 2026-12-05 — PR #222 wire side, PR #223 display side).
  Wire: every bundled driver sends the upstream-equivalent thinking
  parameters for the active level (`reasoning_effort` for the OpenAI
  family, budget-based `thinking` + adjusted `max_tokens` for Anthropic,
  `thinkingConfig` budget/discrete for Google, Converse `thinking`/`reasoning`
  fields for Bedrock), honoring the catalog `thinkingLevelMap` + default
  budgets; a level a model/driver does not support is a typed no-op
  (request body unchanged). The level reaches the driver at startup
  (`defaultThinkingLevel`), on `set_thinking_level` and on every model swap.
  Display: thinking content streams as `thinking_delta` TUI events into a
  dimmed, collapsible thinking block (theme `thinkingText`; `ctrl+t` /
  `app.thinking.toggle` collapses all blocks into the `Thinking...` label,
  upstream `hideThinkingBlock` semantics); the turn stores the thinking text
  (+ the Anthropic signed-thinking `thinkingSignature`) in the session
  transcript (the upstream `{type:"thinking"}` block), and RPC carries
  `thinking_start/delta/end` message events + the thinking content item.
  Divergences (v0): no per-model `compat.thinkingFormat` variants
  (zai/qwen/deepseek/openrouter/…), no settings-level `thinkingBudgets`
  overrides, no adaptive `block_binding` + binding-controls beta (all
  E5S13/signature territory), plugin drivers take the level as a typed
  no-op (E4S1 plugins own their wire), thinking blocks are not replayed
  into provider requests in v0 (the signature is stored for it), and the
  per-run click override from upstream is out (the global toggle covers it).

#### P1-4 — Model/provider CLI surface: thin
- **Symptom:** no `--api-key`, `--models`, `--list-models`, `--thinking`,
  `--export`, `-c/--continue`, `--session-id`, `--session-dir`, `--no-session`,
  `-n/--name`, `--system-prompt/--append-system-prompt`, `-e/-ne`, `--no-mcp`,
  `--skill`, theme flags, `--verbose`, `--offline`; no positional prompt /
  `@file` / piped-stdin one-shot; non-TTY without `-p` emits pi-rust's NDJSON
  log instead of auto-selecting print mode (upstream: non-TTY ⇒ print). The
  only model list is the TUI `/model` picker. `auth` has `login` only — no
  `logout/check/print-api-key/print-bearer-token`.
- **Evidence:** `R/docs/cli-reference.md` (diff-tested, complete);
  `R/src/cli.rs:245-246` (only `auth` + `ext` subcommands).
- **Upstream counterpart:** `U/docs/cli.md`, `U/docs/cli-integration.md`.
- **Tracking:** **tracked — E5S12** (covers the flags incl. the auth
  subcommands and mode auto-selection).

#### P1-5 — MCP remainder: management, OAuth, resources
- **Symptom:** the core MCP client is solid (verified: stdio server, tool
  declaration + call, naming `mcp__<server>__<tool>`), but there is no
  `pi mcp add/remove/list/login/logout` CLI, no `/mcp` TUI manager, no
  OAuth/`auth` servers (typed skip), no resource tools
  (`list_mcp_resources`/…), no `mcp.log`. A user managing multiple servers
  hand-edits `mcp.json`.
- **Evidence:** `R/src/mcp.rs` (methods: initialize/tools list+call/
  `tools_list_changed`; no oauth/resources); `R/src/cli.rs` (no `mcp`
  subcommand — verified: `pi-rust mcp list` → `fatal: unknown argument`);
  Nov audit §2 #36.
- **Upstream counterpart:** `U/docs/mcp.md`, `U/src/core/mcp-servers.ts`.
- **Tracking:** **tracked — E5S9**.

#### P1-6 — Release-default sidecar-skip drops the js/ts built-ins (codemode/llama/tool-search)
- **Symptom:** the WP-1210 "Rust-only" rule skips the Node sidecar when no TS
  extension is discovered and Rust-native work exists. Every non-musl release
  bundles `core-ext/` → a release user **without any TS extension** runs
  Node-free and silently **loses codemode, llama and tool-search** (the
  sidecar's js/ts built-ins; upstream ships them always). Consequences: MCP
  servers that auto-activate codemode don't work, `tool_search` cannot search
  core MCP tools (already weakened per Nov audit #44), local llama models are
  unavailable — until the user adds any TS extension, which re-spawns Node.
  Documented in the ABI doc, but it is a **default-release behavior change in
  v1.4.0 that no E5 story tracks**, and it degrades the out-of-box release vs
  both upstream and pi-rust ≤1.3.x.
- **Evidence:** `R/src/cli.rs:807-821` (the rule + comment);
  `R/docs/core-extension-abi.md:535-554` ("extensions are unavailable on a
  Rust-only run (until their own core-native stories)");
  `R/.github/workflows/release.yml:266-293` (packed `core-ext/` in every
  non-musl artifact); verified: packed-dir run prints
  `[core] Rust-only run (no TS extensions) — sidecar not started`, dev-tree
  run spawns the sidecar with the 3 built-ins.
- **Upstream counterpart:** `U/src/extensions/{codemode,llama,tool-search}`
  (always loaded built-ins).
- **Tracking:** **tracked — E5S15–E5S17** (D22 answered 2026-12-03, option
  (b): the Rust-only rule stays, the three built-ins are ported core-native —
  [ADR 0007](../adr/0007-core-native-builtins.md); proposal 2.C superseded, recorded 2026-12-05).

#### P1-7 — RPC is 1 of 33 commands; no embedding SDK
- **Symptom:** `--mode rpc` answers `Unknown command` for 32 of 33 upstream
  RPC commands (only `prompt` works) — external drivers (the upstream
  `RpcClient`, IDE integrations, custom UIs) break at the first real command;
  there is no in-process SDK counterpart.
- **Evidence:** `R/src/cli.rs:1833-1874` (the single-`prompt` match);
  Nov audit §2 #6, #49.
- **Upstream counterpart:** `U/docs/rpc-commands.md` (33 commands),
  `U/docs/sdk.md`.
- **Tracking:** **tracked — E5S3 (RPC), E5S14 (SDK)** (D20: full parity is a
  product goal).

#### P1-8 — No package management, no self-update
- **Symptom:** no `pi install/remove/uninstall/list/update/config` — TS
  extensions with npm deps need manual `npm install`; extension distribution
  (the upstream `pi install pi-…` flow) doesn't exist; no `pi update`
  (native-binary lifecycle has no updater, no version check). `ext new`
  scaffolds Rust extensions, but see P2-2 for the checkout requirement.
- **Evidence:** `R/docs/cli-reference.md` (subcommands: `auth login`,
  `ext new` only); verified `pi-rust update`/`config` → `unknown argument`.
- **Upstream counterpart:** `U/docs/packages.md`, `U/docs/cli.md` §Update.
- **Tracking:** **tracked — E5S8** (deferred per D21, but it owns the user
  surface).

### P2

#### P2-1 — TUI advanced terminal features
- **Symptom:** no mouse (selection/scroll-wheel), no inline image display
  (kitty/iterm2), no OSC 52 clipboard / `/copy`, no OSC 8 hyperlinks, no
  external editor (`$VISUAL`/`$EDITOR`), no file autocomplete, no `/settings`
  menu, no `/reload`; **scrollback is bare Up/Down one line at a time**
  (after history is exhausted) — no PageUp/PageDown, no wheel. A long session
  is hard to review in the TUI.
- **Evidence:** no mouse/OSC/kitty/external-editor code in `R/src/tui/`;
  `R/src/tui/mod.rs:1171-1190` (Up/Down = history-then-scroll-by-one);
  verified TUI captures (no wheel/selection handling).
- **Upstream counterpart:** `U/src/modes/interactive/interactive-mode.ts`
  (mouse, external-editor.ts, selection), `U/docs/keybindings.md`.
- **Tracking:** **tracked — E5S10** (line-by-line scrollback is inside its
  "scroll" surface).

#### P2-2 — `ext new` (Rust extension authoring) requires a source checkout
- **Symptom:** the v1.4.2 scaffold writes a **path dependency** to the
  `pi-ext` crate, resolved from the checkout the binary came from or by
  walking up from the cwd. From an **installed release binary** in a home
  dir, resolution fails: `pi-ext not found — pass --pi-ext <path>…` (typed
  error). A release user who wants to author a Rust extension must first
  `git clone` pi-rust — the `pi-ext` crate is pre-stable 0.x and not on
  crates.io, and the release tarball doesn't ship its sources.
- **Evidence:** `R/src/ext_new.rs:54-112` (resolution order + `bail!`);
  verified: scaffold from the worktree works (path dep + filtered
  `Cargo.lock`), the scaffolded crate builds (45 s) and **loads and runs** as
  a Rust peer (`--extension-dir`: `spawning Rust extension myext`, 1 tool +
  1 command registered, `session_start` fires; sidecar skipped as Rust-only).
  The happy path (WP-1217) works from a checkout; the release path is the gap.
- **Upstream counterpart:** n/a (pi-rust extra) — the standard is that the
  toolchain ships with the product.
- **Tracking:** **tracked — E5S19** (proposal 2.D recorded in [epics.md](../epics.md) 2026-12-05).

#### P2-3 — Status bar: no token stats, no context usage, no git branch
- **Symptom:** the status line is `provider/model  cwd  session-id`
  (+extension statuses/titles). No prompt/completion token counts, no
  context-window usage % (the daily "am I about to compact?" signal), no git
  branch. `--print-usage` exists headless (extra feature), but nothing in the
  TUI.
- **Evidence:** `R/src/tui/mod.rs` status bar (tests at 2473-2500 show the
  content set); verified captures.
- **Upstream counterpart:** `U/src/modes/interactive/components/footer.ts` —
  "Footer component that shows pwd, token stats, and context usage" (+ git
  branch, extension statuses).
- **Tracking:** **tracked — E5S20** (proposal 2.E recorded in [epics.md](../epics.md) 2026-12-05).
- **Status: fixed (token stats + context usage)** (PR #224, 2026-12-05):
  the status bar now carries the upstream footer stats parts per turn
  (`↑input ↓output RcacheRead WcacheWrite` — nonzero only, `CH{rate}%`
  latest cache-hit rate, `${cost:.3}` nonzero only, and `ctx 38k/200k ·
  19%` computed from the compaction-aware session projection + the
  `estimateContextTokens` anchor, upstream `getContextUsage` semantics).
  Window-less models (the fake) render zeros (`ctx 0/0`). Divergences:
  no git branch segment, no per-run cost-subscription indicator, the
  >70/>90% color coding (the numbers carry it), and upstream's
  "percent unknown until after a post-compaction response" (pi-rust's
  chars/4 fallback always yields a number).

#### P2-4 — Settings surface: 7 fields recognized, 2 of them inert
- **Symptom:** `settings.json` accepts `defaultProvider`, `defaultModel`,
  `defaultThinkingLevel`, `theme`, `defaultProjectTrust` (effective) and
  `sessionDir`, `defaultTools` (**parsed, no consumer** — re-verified: zero
  references outside `config.rs`). The ~40 other upstream fields (compaction
  knobs, retry, shell, interaction, display, network, telemetry…) are ignored
  silently (unknown keys ignored).
- **Evidence:** `R/src/config.rs:15-39` (the 7 fields); Nov audit §2 #39.
- **Upstream counterpart:** `U/docs/settings.md` (~45 fields).
- **Tracking:** `defaultTools` → **E5S4** (delivered, PR #220); `sessionDir`
  and the rest → **E5S21** (proposal 2.F recorded in [epics.md](../epics.md)
  2026-12-05).
- **Status: fixed (the E5S21 slice)** (PR #225, 2026-12-05): `sessionDir` is
  consumed (session files land directly under it — the upstream flat layout;
  the TUI `/resume` picker and `--list-sessions` list it too), unknown
  top-level keys get a one-time stderr diagnostic naming the key (the run
  proceeds — still ignored, just no longer silently), and the next
  most-used fields are wired: `compaction` (`enabled` / `reserveTokens` /
  `keepRecentTokens` → the auto-compaction settings; explicit
  `enabled: false` disables it), `shellPath` (the bash tool's shell, `~`
  expanded) and `hideThinkingBlock` (the TUI starts with thinking blocks
  collapsed, E5S2). The `PI_*` env contract from P2-7 landed with it. The
  remaining ~35 upstream fields (interaction/display/network/telemetry,
  `retry.*` → E5S13) stay out; `--session-dir` (CLI parity) is E5S12.

#### P2-5 — Provider wire fidelity (compat/retry/cache)
- **Symptom:** no `compat` flag machinery, naive single retry, no prompt
  caching — proxy/compat endpoints behave less correctly; no cache stats.
- **Evidence:** Nov audit §2 #3, #52 (no change in v1.4.x).
- **Upstream counterpart:** `U/docs/models-configuration.md` §Compatibility,
  `U/docs/settings.md` (`retry.*`, `cacheWarming`).
- **Tracking:** **tracked — E5S13**.

#### P2-6 — Classifier + image models unreachable
- **Symptom:** codemode is hosted with `models: false` — `models.classify()` /
  `models.generateImages()` / `ctx.modelRegistry` don't exist in pi-rust runs
  (and codemode itself is absent on the release-default Rust-only run, P1-6).
- **Evidence:** `R/sidecar/bridge.mjs:490-495`, `R/sidecar/api.mjs:12-26`;
  Nov audit §2 #30, #31.
- **Upstream counterpart:** `U/docs/models.md` (classifier/image sections).
- **Tracking:** **tracked — E5S11**.

#### P2-7 — Environment-variable parity
- **Symptom:** no `PI_*` process markers (`AI_AGENT`, `PI_CODING_AGENT`), no
  bash-tool session env injection (`PI_SESSION_ID/FILE/PROVIDER/MODEL/
  REASONING_LEVEL` — scripts the model runs can't tell which session they're
  in), no `PI_OFFLINE`/`PI_PACKAGE_DIR`/telemetry/terminal overrides.
- **Evidence:** Nov audit §2 #40 (no change in v1.4.x).
- **Upstream counterpart:** `U/docs/environment-variables.md`.
- **Tracking:** checkbox in **E5S21** (recorded 2026-12-05; the remaining
  `PI_OFFLINE`/`PI_PACKAGE_DIR`/telemetry/terminal overrides stay with E5S12
  as it lands).
- **Status: fixed (the E5S21 slice)** (PR #225, 2026-12-05): the pi process
  sets `PI_CODING_AGENT=true` + `AI_AGENT=pi` (upstream `cli/setup.ts` /
  `rpc-entry.ts`), and the bash tool injects `PI_SESSION_ID` /
  `PI_SESSION_FILE` / `PI_PROVIDER` / `PI_MODEL` / `PI_REASONING_LEVEL` into
  its shell child — with upstream `bash.ts` semantics (the inherited parent
  values are stripped first, so a nested pi never leaks the parent's
  session; unset values stay unset). `PI_OFFLINE`/`PI_PACKAGE_DIR`/
  telemetry/terminal overrides stay with E5S12.

#### P2-8 — Cosmetic: `[pi-ext]` startup lines leak before the TUI alt-screen
- **Symptom:** in TUI runs with bundled core-exts, six
  `[pi-ext] core extension ready: …` lines print to the terminal before the
  alt-screen opens (the TUI log-file routing doesn't cover these early lines).
- **Evidence:** PTY capture `/tmp/gapaudit/tui-plan.raw` (lines precede
  `ESC[?1049h`); `R/src/coreext.rs` report-line logging.
- **Upstream counterpart:** n/a (pi-rust extra).
- **Tracking:** **fixed in [PR 217](https://github.com/ripmav/pi-rust/pull/217)**
  (the `initial_ctx` seed's additive `logFile` routes the in-process
  init lines through the core's log sink — `docs/core-extension-abi.md`,
  `docs/tests/core_ext.md` T-06); no story needed, per the note above.

---

## 3. Shortest path to daily-driver

The 3–5 stories whose delivery would change a user's answer most (impact per
unit of effort, not raw impact):

1. **E5S1 — System prompt + context-file discovery (P0-2).** Every single
   real session gets better, immediately, for all providers and all users.
   It is the difference between "an agent that knows the project" and "an
   echo box with tools". The bundled `prompt-customizer`/`claude-rules`
   core-exts (v1.4.2) prove the injection machinery works; the story is the
   default prompt itself.
2. **E5S4 — Remaining built-in tools + tool selection (P1-1).** `grep`/
   `find`/`ls` are the highest-frequency coding-agent calls; today every
   search costs a bash round-trip with weaker results. Small surface
   (four tool schemas + the inert `defaultTools`), big daily feel.
3. **P1-6 — keep the js/ts built-ins on the release-default Rust-only run**
   (resolved by D22, 2026-12-03 → **E5S15–E5S17**, [ADR 0007](../adr/0007-core-native-builtins.md):
   the Rust-only rule stays, the three built-ins are ported core-native — the
   port itself, not the one-paragraph decision, is the cost).
4. **E5S5 (+`/compact`) — In-session session management + output (P1-2).**
   The daily loop is *work → next day → pick up*: CLI `--resume` covers
   pickup, but `/new`, `/name`, `/tree` and `/export` are what make sessions
   *manageable* in the product, and `/compact` (folded into E5S5, 2026-12-05) is the manual
   safety valve for long sessions.
5. **E5S18 (from proposal 2.A) — first-run onboarding + real default model (P0-1).**
   Small story, outsized first-week impact: a first-run notice/flow (theme +
   "pick a provider or run `/login`"), and — critically — **don't silently
   default to `fake`**: either require/offer a real model on first run or at
   least flag `fake/fake` unmistakably in the status bar. Without this, the
   product's worst moment (first prompt gets echoed back) stays.

Close behind (next wave, in impact order): **E5S2** (thinking wire effect +
display — the quality ceiling for reasoning models), **E5S6** (the 24
unreachable providers — a hard block for the affected minority), **E5S12**
(CLI surface — unblocks scriptable/one-shot use), **E5S9** (MCP management —
the MCP client itself is done and verified).

What deliberately is **not** in the top 5: E5S8 (packages/self-update —
deferred by D21 for a reason), E5S3/E5S14 (RPC/SDK — real but not day-to-day
for a terminal user), E5S10 (TUI advanced features — nice-to-have polish;
the scrollback piece of it matters most), E5S13 (wire fidelity — proxy users
mainly).

---

## 4. Not tested (explicitly)

- **Live provider streaming** with real API keys (anthropic/openai/google/
  bedrock/plugins): not run (no keys in this environment; mock SSE + fake
  provider cover the client side only). The mock-SSE run proves the
  `openai-completions` wire + `models.json` path end-to-end against a local
  endpoint.
- **OAuth logins** (kimi-coding device flow, radius/github-copilot/xai/meta
  plugin flows): not run (would touch real accounts); only the
  `auth login --api-key` terminal flow was exercised.
- **Windows/macOS targets**: Linux only (this machine); the Windows
  `powershell` tool and the darwin/musl release artifacts are CI's domain.
- **musl artifact**: it ships **without `core-ext/`** (D18) — the M12
  features above (incl. the P1-6 sidecar-skip behavior) were not verified on
  a musl install; on musl the rule should behave like the dev tree (sidecar
  always) — unverified.
- **TUI with a real model's tool-call/thinking rendering**: the fake model
  can't spontaneously produce tool calls or thinking blocks, so TUI rendering
  of those (e.g. a blocked bash dialog, a thinking block) is source-verified
  only, not visually confirmed.
- **`--bench`/perf, codemode scripts, llama router, skills/templates
  end-to-end**: out of scope for a usability pass (skills/templates were
  exercised indirectly via the `/` menu and prompt injection paths).
- **The v1.4.2 release tarball itself**: audit ran the source worktree
  build; the packed `core-ext/` layout was reproduced exactly per
  `release.yml` (same names, same `manifest.json` schema, sha256-verified
  load) rather than downloading the tarball.

---

## 5. Proposed new stories (recorded in [epics.md](../epics.md) 2026-12-05)

Recorded as: 2.A → **E5S18**, 2.B → **E5S5** (folded into its acceptance),
2.C → **E5S15–E5S17** (D22, [ADR 0007](../adr/0007-core-native-builtins.md)),
2.D → **E5S19**, 2.E → **E5S20**, 2.F → **E5S21** (incl. the P2-7 env-var
checkbox). The original proposal text follows (E5 numbers continue the epic;
priorities deliberately unset).

### 2.A — First-run experience: no silent fake default, a first-run flow (P0)
**I want:** a user who installs pi-rust for the first time is not dropped
into the `fake` echo model with no guidance.
**Acceptance:** with a fresh agent dir (no `settings.json`/`auth.json`), the
interactive start shows a first-run flow (theme choice optional; then
provider/model selection or a pointed `auth login <provider>` hint) — modeled
on upstream `first-time-setup.ts` + `login-dialog.ts`; after the flow, a real
model is configured (or the user explicitly chose `fake`, which is then
marked `fake/fake (test model)` in the status bar); a fresh non-interactive
run without a configured model fails with a typed, actionable error (names
`auth login` / `settings.json` / `--provider`) instead of echoing. The
migrating-pi case (existing `~/.pi/agent`) is unaffected — no first-run
prompt when settings/auth already exist.

### 2.B — Manual compaction: `/compact` (P2, small)
**I want:** the user can trigger compaction manually, as upstream's `/compact`
does.
**Acceptance:** `/compact` in the TUI (and the RPC `compact` command once
E5S3 lands) runs the existing auto-compaction path on demand (same heuristic,
prompts and `CompactionEntry` semantics), reports the outcome in the
transcript, and is listed as wired in the `/` menu instead of "not supported
in v0". (Scope note: if the PO would rather grow **E5S5** than add a story,
add this line to E5S5's acceptance.)
- **Status: fixed (the TUI slice)** (E5S5 slice 1, 2026-12-05): `/compact
[instructions]` in the TUI runs the existing compaction path on demand
(same heuristic, prompts and `CompactionEntry` semantics — the entry gains
an additive `reason` field, `manual` vs the auto path's `threshold`),
reports the outcome in the transcript (done / already compacted / too
small / failed — a failed summary call reports `compact: failed —
{reason}`), and is listed as wired in the README command list. Fake-model
runs work (echo-mode fake answers the summary call). Remaining: the RPC
`compact` command (with E5S3) and headless `--compact` (not built).

### 2.C — Release-default built-ins: codemode/llama/tool-search must survive the Rust-only sidecar-skip (P1)
**I want:** a release user without any TS extension still gets the built-in
js/ts extensions (codemode, llama, tool-search), as upstream ships them.
**Acceptance:** on a packed release layout (bundled `core-ext/` present, no
user TS extensions) the three built-ins are available (sidecar spawned for
them, or they are core-native — implementer's call, document the choice);
`docs/core-extension-abi.md` §Rust-only sidecar-skip rule and
`docs/architecture.md` updated; e2e: the Rust-only scenario asserts the
built-ins' presence (e.g. tool-search activation path or a codemode script
runs) — extending the existing `rust_only_run_spawns_no_node` test matrix
(docs/tests/core_ext.md T-02) rather than reverting it.

### 2.D — `ext new` from an installed release (P2)
**I want:** Rust extension authoring works without cloning the pi-rust repo.
**Acceptance:** `pi-rust ext new <name>` from an installed release binary
scaffolds a crate whose `pi-ext` dependency resolves without a checkout —
e.g. the release tarball ships `pi-ext/` sources (or the crate + lock) next
to the binary and the scaffold points at them; the scaffolded `cargo test`
harness passes from the install prefix; `docs/ext-authoring.md` documents
the release path. (Alternative for the PO: publish `pi-ext` to crates.io —
that is a distribution decision, not scope of this story.)

### 2.E — Status bar: token stats + context usage (P2)
**I want:** the daily "how full is my context?" signal in the TUI.
**Acceptance:** the status bar (or an adjacent line) shows prompt/completion
token totals and context-window usage (e.g. `ctx 38k/200k · 19%`) computed
from the session (compaction-aware, upstream `footer.ts` semantics), updated
per turn; fake-model runs show zeros; no new dependency.

### 2.F — Settings parity beyond the five effective fields (P2)
**I want:** `settings.json` fields that users already set in pi actually work
(or are loudly rejected, not silently ignored).
**Acceptance:** `sessionDir` is consumed (session files land under it, CLI
`--session-dir` parity); unknown keys produce a one-time diagnostic naming
the key (instead of silent ignore — or the PO keeps silent-ignore, recorded
in the settings doc); the next fields are chosen from upstream's most-used
(compaction knobs, `retry`, shell) and wired; `docs/cli-reference.md`/README
settings section updated. (`defaultTools` stays with E5S4.)

*Env-var parity (P2-7) is deliberately folded into no story: it can ride
along with 2.F or E5S12 as a checkbox, not a story of its own.*

---

## Appendix — evidence index (this audit's own runs)

| # | Run | Command | Key result |
|---|---|---|---|
| A1 | one-shot | `pi-rust --provider fake --prompt "hi"` | exit 0, NDJSON + transcript |
| A2 | print mode | `… --prompt "hello world" -p` | final text only, exit 0 |
| A3 | sessions CLI | `--list-sessions`, `--resume <id>`, `--fork <id>` | 3 sessions, resume/fork OK |
| A4 | TUI basics | PTY: `hi` → `/` menu → Esc → Ctrl+C | transcript, `/` menu (27 cmds), status bar `fake/fake cwd session-id` |
| A5 | TUI commands | PTY: `/thinking`, `/session`, `/model` | pickers open; `/session` = id/model/cwd only; picker lists 1800+ models incl. `mylab/*` |
| A6 | tools | scenario: bash/read/write/edit on scratch dir | all four executed, file state verified |
| A7 | fresh install | hermetic agent dir, no flags → TUI | `fake/fake` default (P0-1) |
| A8 | models.json | mock SSE + `--provider mylab --model lab-1 -p` | streamed, model-correct |
| A9 | auth | `auth login openai --api-key` (PTY) | prompt + `auth.json` written |
| A10 | subcommands | `auth logout`, `mcp`, `models`, `update`, `config` | only `auth login` + `ext new` exist |
| A11 | MCP | stdio fixture via `mcp.json` | `mcp__fixture__add` declared + called → `sum=42.0` |
| A12 | core-ext dev tree | run from worktree | 0 core-exts (no packed libs, by design) |
| A13 | core-ext packed | staged 6 libs + manifest, `PI_RUST_CORE_EXT_DIR` | 6/6 loaded (sha256-verified) |
| A14 | permission-gate | scenario `rm -rf …` | blocked headless, file untouched |
| A15 | plan-mode | PTY `/plan` ×2-Enter | `ℹ Plan mode enabled…`, `⏸ plan` status |
| A16 | prompt-customizer | headless decision dump | `<tool_guidance>` section injected; base prompt still the one-liner |
| A17 | claude-rules | fixture `.claude/rules/style.md` | `## Project Rules` lists the file |
| A18 | TS compat | `--extension-dir upstream/…/hello.ts` | sidecar `ready: 4 extensions` |
| A19 | ext new | scaffold → `cargo build --release` → `--extension-dir` | peer spawned, 1 tool + 1 command, `session_start` fired |
| A20 | release layout | `release.yml` packing steps | `core-ext/libpi-ext-<name>.so` + `manifest.json` (reproduced exactly) |
