# Writing a pi-rust Rust extension

**Status:** the E1S5 authoring document (WP-1217,
[ADR 0003](adr/0003-workspace-with-pi-ext-crate.md)). This is the guide for
**writing a NEW user extension**. To port an existing upstream TS extension
to a bundled **core** extension (a `core-ext/` cdylib), use the
[porting guide](core-ext-porting-guide.md) instead — a core extension is a
first-party, release-packed, in-process library (ADR 0005/0006) and is NOT
what `pi-rust ext new` scaffolds.

## What a user extension is

A user extension is a **separate process** the core spawns — one process per
extension, NDJSON over stdio, the [bridge protocol](bridge-protocol.md)
([ADR 0001](adr/0001-rust-extensions-as-bridge-subprocesses.md)). From the
core's point of view it is indistinguishable from a TS extension: same
`init`/`ready` handshake, same catalog, same decision/event semantics.
Crash isolation is total (an extension crash drops its tools and resolves
its decisions to protocol defaults; the core keeps running; no respawn).

The framework crate is `pi-ext` (the [stability contract](stability-contract.md)
covers its 0.x policy). Its **user target** turns an `Extension` impl into
that process; the entire `main` is:

```rust
fn main() {
    pi_ext::process::run(MyExtension);
}
```

## Scaffolding

`pi-rust ext new <name>` (in any directory; the default `--dir` is the
current directory) writes a working skeleton:

```
<name>/
├── Cargo.toml          standalone crate: [workspace] detaches it, pi-ext path dep
├── pi-ext.toml         the discovery marker (name, description, bin)
├── README.md           develop / install / run quickstart
├── .gitignore
├── src/main.rs         one of each of the three API shapes:
│                       a tool (`hello`), a command (`greet`),
│                       an event handler (`on_session_start`)
└── tests/harness.rs    the standalone NDJSON harness (init → ready →
                        tool call → command → event → session_shutdown)
```

- `<name>` is a letter followed by letters, digits, `-` or `_` (a valid
  cargo package + binary name).
- Existing **non-empty** directories are refused (no overwrite) — an
  empty directory is a fine scaffold target (refusing only a
  `Cargo.toml` would clobber a prebuilt Rust extension or displace a
  same-named TS one).
- `--dir <path>` — scaffold into `<path>/<name>`.
- `--pi-ext <path>` — which `pi-ext` crate to depend on (see below).

Out of the box: `cd <name> && cargo test` builds the extension binary
(debug) and runs the harness against it — green. This works **from an
installed release as well as from a dev checkout** — no cloning of the
pi-rust repo needed (see "The pi-ext dependency" below): the release
tarball ships the `pi-ext/` crate sources + the workspace `Cargo.lock`
next to the binary, and `ext new` resolves them from the install prefix.

## The pi-ext dependency (what actually works)

`pi-ext` is pre-stable 0.x and **is not published on crates.io**
(checked 2026-12-01; publication is a deliberate milestone decision that
comes with the stable extension API, [stability contract](stability-contract.md)
§ Extension API). So the scaffold's `pi-ext` dependency cannot be a crates.io
coordinate. What works:

1. **Path dependency (the default, what `ext new` writes).** `ext new`
   resolves `pi-ext` in this order: (1) `--pi-ext <path>`; (2) the
   **installed-release layout** — the `pi-ext/` crate sources the release
   tarball ships next to the running binary (`<exe dir>/pi-ext`, with the
   workspace `Cargo.lock` next to it; every release target ships them);
   (3) the source
   tree the running `pi-rust` binary was built from (`<root>/target/
   {debug,release}/pi-rust` → `<root>/pi-ext`); (4) an enclosing pi-rust
   checkout found by walking up from the cwd. It then writes
   `pi-ext = { path = "<resolved>" }` into the scaffold's `Cargo.toml` and
   **copies the lock from the resolved root** (the install prefix or the
   checkout) into the scaffold, filtered to
   the scaffold's dependency closure and re-emitted at lock `version = 3`
   — the standalone build pins the same dependency versions the checkout
   compiled (a fresh standalone resolution could pick newer versions and
   force a cold download + compile of the whole tree), without
   workspace-member entries, and the lock stays readable by older cargo
   (the workspace lock is v4, which cargo < 1.78 rejects). The
   `Cargo.toml` also carries an
   empty `[workspace]` table so the crate is standalone no matter where you
   put it (a real extension dir, e.g. `~/.pi/agent/extensions/<name>/`, is
   not in the pi-rust workspace).
2. **Git dependency** (ADR 0003: the template "depends on it by
   path/git"): edit the `Cargo.toml` to
   `pi-ext = { git = "https://github.com/ripmav/pi-rust.git", rev = "…" }`
   (or `branch`). Works from any machine with network access; pin a `rev`
   for reproducible builds.
3. **Vendored copy**: copy the `pi-ext/` directory next to your extension
   and point the path at it. No checkout, no network; you re-pin manually.

### The two supported paths

- **From an installed release (the happy path — no checkout).** The release
  tarball packs the `pi-ext/` crate sources + the workspace `Cargo.lock`
  next to the binary (`.github/workflows/release.yml`). Run
  `pi-rust ext new <name>` from anywhere: the scaffold's path dependency
  points at `<install prefix>/pi-ext`, the shipped lock is copied and
  filtered into the scaffold, and `cd <name> && cargo test` is green
  straight from the install. (install.sh copies the whole tarball tree,
  so the layout survives the install; the release pipeline asserts the
  tarball carries them.)
- **From a dev checkout.** Running a binary built from the source tree
  (or being inside an enclosing checkout) resolves `pi-ext` from the
  checkout itself — same scaffold, same filtered lock, and the shared
  `CARGO_TARGET_DIR` trick below applies.

The scaffold's build is fast against its own checkout: point
`CARGO_TARGET_DIR` at the checkout's `target/` and cargo reuses the
workspace's compiled `pi-ext` + dependency artifacts (only the extension
itself compiles).

A **plain Rust binary with no `pi-ext` dependency** can also speak the
protocol (ADR 0001: the protocol is language-agnostic — anything that
speaks bridge v6 works): you hand-roll the `init`/`ready` handshake and
the dispatch loop against [bridge-protocol.md](bridge-protocol.md). That
path is supported by the protocol spec but has no framework ergonomics
(no typed `pi`/`ctx` mirror, no panic-safety harness) and is not what the
scaffold generates.

## Build and install

```
cargo build --release
```

The core **does not build extensions** — `pi-ext.toml`'s `bin` points at an
already-built executable (relative to the extension's directory). The
scaffolded manifest points at `target/release/<name>`, so a fresh scaffold
builds once and is installable as-is:

| Location | Scope | Trust gate |
|---|---|---|
| `~/.pi/agent/extensions/<name>/` | agent | always loaded |
| `<project>/.pi/extensions/<name>/` | project | only when the project is trusted |
| `pi-rust --extension-dir <path>` | CLI | always loaded |

Rebuild and, if you moved the crate, keep `bin` pointing at the binary.
Cross-platform: a single `bin` works on every platform — on windows the
core resolves the bare path to its `.exe` variant when the bare file is
missing (`cargo build` emits `<name>.exe` there, the manifest keeps the
bare name). To CROSS-COMPILE for other triples, use a per-target table
instead (the build host's triple is selected; cargo puts each target's
output under `target/<full-triple>/release/`):

```toml
name = "my-ext"
[bin]
aarch64-unknown-linux-gnu = "target/aarch64-unknown-linux-gnu/release/my-ext"
x86_64-unknown-linux-gnu  = "target/x86_64-unknown-linux-gnu/release/my-ext"
```

## Discovery paths (what the core scans)

Owned by the core since WP-1208 (ADR 0004; implementation:
[src/discovery.rs](https://github.com/ripmav/pi-rust/blob/main/src/discovery.rs)).
Three scopes, in this order:

1. **Project scope:** `<cwd>/.pi/extensions`
2. **Agent scope:** `<agentDir>/extensions` — the agent dir resolves like
   upstream `getAgentDir`: `--agent-dir` > env `PI_CODING_AGENT_DIR` >
   `~/.pi/agent`
3. **CLI scope:** each `--extension-dir <path>`, in the order given
   (repeatable)

Within each directory, entries are walked **alphabetically** (byte order),
**one level, no recursion**. Paths are deduped by their lexical absolute
form (per kind). Classification of each candidate:

- a **subdirectory containing a `pi-ext.toml` manifest** → a **Rust
  peer** (spawned by the core over the bridge). The manifest wins even if
  the directory also has an `index.ts`/`index.js`.
- a **file ending in `.ts` or `.js`** → a **TS extension** (added to the
  explicit list the sidecar loads; any other file — `.mts`, `.cts`, `.md`,
  … — is ignored).
- a **subdirectory without a manifest**: its `package.json`
  `pi.extensions` array (a non-empty array of strings, existing paths, in
  declared order), else `index.ts`, else `index.js` — whichever exists are
  the TS entry points (file paths, not the directory). A subdirectory with
  none of these is ignored.

A `--extension-dir` path that is itself a Rust extension dir (manifest at
its root) is that one Rust peer; a file path is one TS entry; a dir with
its own entry point (`package.json` `pi.extensions`, `index.ts`,
`index.js`) is a TS entry; a plain container dir is scanned like the
others. Broken symlinks and unreadable entries are skipped.

**The `pi-ext.toml` manifest** (exact keys — a small hand-rolled TOML
subset, no other syntax is accepted):

```toml
# required, the extension's identity
name = "my-ext"
# optional
description = "a description"

# A single bin (any platform): the executable to spawn.
bin = "target/release/my-ext"
```

- `bin` is a string OR a `[bin]` table keyed by target triple (above).
  A relative `bin` is resolved against the extension's directory.
- Parser constraints: values are basic (double-quoted) strings; comments
  are **whole-line `#` only** (a trailing comment after a value is a parse
  error); unknown keys/sections are a clean error.
- **Clean-error contract:** a missing/unreadable/unparseable manifest, a
  missing `bin` for the host triple, a `bin` that does not exist, or a
  `bin` that is not executable is a **logged diagnostic + skip** — never a
  crash, and it never prevents the other extensions (Rust or TS) from
  loading. The run continues.

## The trust gate (project scope)

Project-scope Rust extensions (under `<cwd>/.pi/extensions`) are **inert
unless the project is trusted**: the core skips them at the classification
step with a diagnostic (`trust gate: Rust extension … skipped (untrusted
project scope)`) — they are **never spawned** (zero effect: their tools
are absent, exactly as if the extension were not there). Agent-scope and
CLI-scope (`--extension-dir`) Rust extensions are **not trust-gated**.
(For TS extensions the core passes the full list — project scope included
— and the sidecar's existing `projectTrusted` gate excludes project-scope
entries when untrusted, unchanged.)

Trust is the WP-1102 resolution, reused for extensions (ADR 0004 — the
gate is shared, not forked). How a project becomes trusted:

- **Interactive (TUI):** when resolution reaches the "ask" step, the
  startup prompt offers five options (upstream order/labels): **Trust** ·
  **Trust parent folder (X)** · **Trust (this session only)** ·
  **Do not trust** · **Do not trust (this session only)**. Non-session-only
  selections persist; session-only ones apply to the run without writing.
  The TUI's `/trust` slash command re-opens the selector, persists the
  decision and reports `Saved trust decision: …` (restart pi for it to take
  effect).
- **CLI:** `--approve`/`-a` (trust for this run) / `--no-approve`/`-na`
  (deny for this run) — the override wins over everything else.
- **Persistent store:** `<agentDir>/trust.json` —
  `{ "<canonical-path>": true | false | null }`, per-path with
  **nearest-ancestor** lookup (a decision for a parent dir covers
  everything below it; `null` clears).
- **Setting:** `defaultProjectTrust` in `<agentDir>/settings.json`:
  `"ask"` (default) | `"always"` | `"never"` — the fallback before the
  interactive step.

Resolution order (upstream `resolveProjectTrusted`): CLI override → no
trust-requiring resources → **trusted** (clean dirs never prompt) → stored
decision → `defaultProjectTrust` → interactive prompt → headless →
**not trusted** (default-deny). The trust-requiring resources are every
project surface pi-rust reads: `settings.json`, `mcp.json`, `skills`,
`prompts`, `extensions` under `<cwd>/.pi/` — a project that only ships
`<cwd>/.pi/extensions` is trust-requiring.

## The UI surface (and the no-UI defaults)

The `init` handshake carries `capabilities.ui` — the `extension_ui_request`
methods the core implements: the **TUI advertises**
`["select", "confirm", "input", "editor", "notify", "custom"]`; a
**headless run advertises `[]`** (print/json/rpc modes, no TTY). An empty
list keeps the upstream noOp UI context: `ctx.has_ui` is `false` and
everything below resolves to its upstream default **without a round-trip**.

Blocking dialogs (req/resp `extension_ui_request` /
`extension_ui_response`; the `init`-negotiated `timeoutMs` — 30000 from the
core — is the fallback timeout; a timeout resolves to the upstream
default):

| `ctx.ui` method | Returns | No-UI / timeout / dismiss default |
|---|---|---|
| `select(title, options)` | `Option<String>` | `None` |
| `confirm(title, message)` | `bool` | `false` |
| `input(title, placeholder)` | `Option<String>` | `None` |
| `editor(title, prefill)` | `Option<String>` | `None` |
| `custom(factory)` (v6 pane) | `Option<Value>` | `None` — the factory is never run |

Fire-and-forget (no response; always emitted, resolved locally when
unsupported):

| `ctx.ui` method | Notes |
|---|---|
| `notify(message, kind?)` | `kind`: `info` \| `warning` \| `error`; headless records it, does not render |
| `set_status(key, text)` | TUI status bar (keyed); `None` clears |
| `set_widget(key, lines)` | **documented delta:** the pi-rust TUI has no widget area — the request lands in the TUI event log (recorded, not rendered); carry the progress in `set_status` instead |
| `set_title(title)` | terminal window/tab title |
| `set_editor_text(text)` | the core input editor text |

An advertised-but-timed-out or dismissed dialog resolves to the same
defaults as no-UI, so extension code written against the defaults is
headless-safe as-is (gate dialog-dependent paths on `ctx.has_ui` if the
behavior should differ).

## Versioning

- **`pi-ext` (the API): pre-stable 0.x policy** — breaking changes to the
  `pi`/`ctx` surface are allowed in **minor** releases and carry a
  migration note in that version's release notes (the record:
  [stability contract](stability-contract.md) § Extension API — WP-1206
  `ProviderStreamFn` `Box`→`Arc`; WP-1216 `&Pi` handler parameters;
  WP-1216 core-extension C ABI v2, which does not affect user extensions).
  Non-breaking additions ship any time. A **stable** extension API is a
  deliberate milestone decision (not a version-number change); only after
  it do the v1-freeze and deprecation policy apply to `pi-ext`.
- **Bridge protocol: v6 wire, additive-only.** New optional fields,
  commands or events may be added; existing wire shapes are never removed
  or renamed. Unknown or unsubscribed event names are logged and ignored,
  never fatal, in both directions.
- **`protocolVersion`: what you declare, what you get.** A user extension
  speaks the **v6** wire. The core currently sends `protocolVersion: 7`
  (v7 = v6 + the sidecar-only `init.extensions` list —
  [§ Core-owned discovery](bridge-protocol.md)); a Rust peer receives that
  same v7 `init`, **must accept 6 or 7**, and **ignores the
  `extensions` field** (it is one extension each, discovered directly).
  Your standalone harness may speak v6 (the scaffold's does, plus one test
  pins v7 acceptance). If a future core bumps the protocol past what your
  `pi-ext` accepts, the extension gets an init error and is skipped with a
  diagnostic (clean-error contract) — upgrade `pi-ext` to fix it.

## Running an extension standalone (the NDJSON harness)

You never need the full binary to develop: the extension speaks NDJSON on
stdio, so you can run its binary directly and feed it protocol lines.

**The scaffold's harness** does this for you — `cargo test` in the
extension dir spawns the debug binary and asserts: the v6 `init`
handshake (success + `apiVersion: 0` + the `ready` catalog), the
`extension_tool_call` round-trip, the `command` round-trip, the
`session_start` fire-and-forget event (no response), the v7 init
acceptance, and `session_shutdown` → exit 0.

**By hand** (the same contract the core uses): every command line is
`{ id, type, …payload }`; responses echo `id`; fire-and-forget events
expect no response. The protocol is turn-based RPC — a blocking command
gets its response line before the next one is sent (the core always
waits; a `session_shutdown` arrives only when the session ends, after all
pending command responses). For a one-shot pipeline, simply omit
`session_shutdown`: stdin EOF also ends the process with exit 0:

```sh
cd my-ext && cargo build --release
( printf '%s\n' \
  '{"id":"init-1","type":"init","protocolVersion":6,"capabilities":{"ui":[],"timeoutMs":30000}}' \
  '{"id":"tc-1","type":"extension_tool_call","toolCallId":"1","toolName":"hello","input":{"name":"World"}}' \
  '{"id":"g1","type":"command","name":"greet","args":"x"}' \
  '{"id":"ev-1","type":"session_start","event":{"type":"sessionStart","reason":"startup"}}' \
) | ./target/release/my-ext
```

Expected stdout: first the `init` response
(`{"id":"init-1","type":"response","command":"init","success":true,"data":{"apiVersion":0}}`)
and the `ready` catalog (the handshake completes before dispatch
starts), then the `hello` tool response
(`data.content[0].text` = `"Hello, World!"`) and the `greet` command
response (`data.args` = `"x"`) — **in either order**: the runtime runs
one concurrent task per line, so correlate each response by its echoed
`id` (a sequential, one-request-at-a-time pipeline IS ordered); and
nothing for the fire-and-forget `session_start`. Exit code 0 (stdin EOF;
an explicit
`{"id":"…","type":"session_shutdown","event":{"type":"sessionShutdown","reason":"user"}}`
line exits 0 as well — the scaffold's harness test drives it).

With a TUI-style UI attached, send `"capabilities":{"ui":["select",
"confirm","input","editor","notify","custom"],"timeoutMs":30000}` in
`init` and answer the extension's `extension_ui_request` lines with
`{"id":"<dialog id>","type":"extension_ui_response",…}` — the full line
shapes are in [bridge-protocol.md](bridge-protocol.md).

## Where this leaves you

- **The full API surface** — every `pi.*` / `ctx.*` method, the decision
  events, the schema helpers: `pi-ext`'s rustdoc (`pi_ext::pi`), enforced
  1:1 against the bridge v6 catalog by the parity test
  (`pi-ext/tests/parity.rs`).
- **The protocol spec:** [bridge-protocol.md](bridge-protocol.md).
- **The runtime semantics** (N-peer order, degradation, tool collisions,
  the Rust-only sidecar-skip rule): [architecture.md](architecture.md)
  § Extension path.
- **Porting an upstream TS extension to a core extension** (cdylib, the
  `core-ext/` payload): [core-ext-porting-guide.md](core-ext-porting-guide.md).
