# pi-rust CLI reference

This file is the exact output of `pi-rust --help` — `tests/cli_help.rs`
fails if the two ever drift (WP-907 acceptance: CLI reference matches the
actual flags, diff-tested).

```
usage: pi-rust [options] [--] [@files...] [messages...]

  --extension-dir <path>    extension directory (repeatable; after the project .pi/extensions and the agent dir)
  --agent-dir <path>        agent directory (default: $PI_CODING_AGENT_DIR or ~/.pi/agent)
  --isolated                use a fresh temporary agent dir (hermetic)
  --scenario <path>         scenario JSON (one of --scenario/--prompt/--template)
  --prompt <text>           one prompt (one of --scenario/--prompt/--template)
  --template <name> [args]  expand a prompt template into the prompt (one of the three; args map to $1..$9)
  --image <path>            attach an image to the prompt (repeatable; png/jpeg/gif/webp; needs --prompt/--template/a message)
  --provider <id>           model provider (default: settings or fake)
  --model <id>              model id (default: settings defaultModel)
  --api-key <key>           API key for this run only (never written to auth.json; needs a model)
  --thinking <level>        thinking level: off, minimal, low, medium, high, xhigh, max
  --models <patterns>       comma-separated startup model scope (exact ids, case-insensitive * globs, optional :<thinking>)
  --list-models [search]    list available models (optional fuzzy search), then exit
  --command <name> [args]   run an extension command after ready (repeatable)
  --session-file <path>     explicit session file location
  -c, --continue            continue the most recent session for the cwd
  --session <path|id>       open a session by file path or full/partial id
  --session-id <id>         use the session with this id for the cwd, creating it otherwise
  --session-dir <dir>       session storage/lookup dir (beats the sessionDir setting)
  --no-session              run without writing a session file
  -n, --name <name>         set the session name at start
  --resume <file|id>        resume an existing session
  --fork <file|id>          fork a new session from an existing one
  --list-sessions           print the session listing as NDJSON, then exit
  --print-usage             emit a cumulative usage event before the transcript
  -p, --print               print mode: stdout = final assistant text only (same as --mode text)
  --mode <m>                text|json|rpc — text = --print; json = upstream-shaped event stream; rpc = the upstream NDJSON command protocol on stdin/stdout, the full 33-command surface (no --prompt/--scenario) — see docs/rpc.md
  --bench                   measure the perf baseline (cold start, idle RSS, bridge throughput), then exit
  --approve, -a             Trust project-local files for this run
  --no-approve, -na         Ignore project-local files for this run
  --tools, -t <list>        tool selection: an allowlist (read,bash,*, mcp__x) or, all-entries, +name/-name modifiers on the default (see --exclude-tools)
  --exclude-tools, -xt <list>  remove tools by name or * pattern (applies to built-ins, MCP, extension tools)
  --no-builtin-tools, -nbt  start with all built-in tools disabled (MCP/extension tools kept)
  --no-tools, -nt           start with all tools disabled (built-ins, extension, MCP)
  --system-prompt <text>    replace the system prompt (text or an existing file path)
  --append-system-prompt <text>  append text or a file to the system prompt (repeatable)
  -e, --extension <path>    load an extension file or directory (repeatable; joins --extension-dir)
  -ne, --no-extensions      skip discovered/configured extensions (explicit -e paths still load)
  --no-mcp                  disable built-in MCP support (no servers connect, no MCP tools)
  --skill <path>            load a skill file or directory (repeatable)
  -ns, --no-skills          skip discovered/configured skills (explicit --skill paths still load)
  --prompt-template <path>  load a prompt template file or directory (repeatable)
  -np, --no-prompt-templates  skip discovered/configured templates (explicit paths still load)
  --theme <path>            load a theme file or directory (repeatable)
  --use-theme <name[/name]> select the initial interactive theme for this run
  --no-themes               skip discovered/configured themes (explicit --theme paths still load)
  -nc, --no-context-files   skip AGENTS.md/CLAUDE.md discovery
  --verbose                 verbose startup info on the core log
  --offline                 no startup network activity (pi-rust is already network-free: the catalog is the bundled snapshot; sets PI_OFFLINE for children)
  --tui-mode <mode>         regular|fullscreen (v0: fullscreen only — regular warns)
  --export <input> [output] export a session file to HTML and exit (output = the first positional message or a derived name)
  --version                 print the version and exit
  -h, --help                show this help and exit

positional input: messages and @files (a message may follow -- so it can begin with -); non-TTY stdin is prepended. With a non-TTY stdin or stdout and no explicit mode, print mode is selected (upstream cli-integration.md).

subcommands:
  auth login <provider>     log in to a provider (account or --api-key); --no-browser prints URLs
  auth logout <provider>    remove the stored credentials for a provider
  auth check [--provider|--model] [--json] [--credentials] [--no-refresh]
                            print ready/not_ready/invalid (exit 0/1/2)
  auth print-api-key [--provider|--model]
                            print the resolved API key
  auth print-bearer-token [--provider|--model] [--min-expiry <duration>]
                            print a resolved OAuth bearer token (v0: no refresh)
  ext new <name>            scaffold a new Rust extension into <name>/ (--dir, --pi-ext; see docs/ext-authoring.md)
  mcp add <name> [--] <command...>
                            add an MCP server to the agent-dir mcp.json (--url <url> for HTTP;
                            --env/--cwd/--exposure/--description; pi mcp --help for all)
  mcp remove <name>         remove an MCP server from mcp.json
  mcp list                  show configured MCP servers + live state (exit 1 on failure)
  mcp login <name>          typed rejection: OAuth sign-in ships with E3S6 (D17 backlog)
  mcp logout <name>         typed rejection: OAuth sign-out ships with E3S6 (D17 backlog)
  serve [--data-dir <dir>] [--agent-dir <dir>] [--session-dir <dir>]
                            run the server daemon in the foreground (E7S2): takes the socket lock,
                            holds the session store + agent dir, answers ping/status (D27-D29)
  status [--data-dir <dir>] [--json]
                            ask the running server for its status (exit 1 when none runs)
  supervise [--data-dir <dir>] [--agent-dir <dir>] [--session-dir <dir>]
                            run the server under the E7S3 supervisor: detaches, leads a process
                            group, restarts the serve child after a crash (backoff 1/2/4/8/16 s),
                            refuses a start that will not come up; stop it with SIGINT/SIGTERM
  start [--data-dir <dir>] [--agent-dir <dir>] [--session-dir <dir>]
                            start the server under the supervisor (E7S5): refuses when a server is
                            already managed (pid file live or the channel answers), spawns
                            `supervise`, waits until the server serves (exit 0)
  stop [--data-dir <dir>]
                            stop the supervised server (E7S5): SIGTERM to the supervisor (POSIX) or
                            a stop-request file it polls (Windows); waits for exit + lock release
  restart [--data-dir <dir>] [--agent-dir <dir>] [--session-dir <dir>]
                            stop (if running) then start (E7S5) — from cold: plain start
  list [--data-dir <dir>] [--json]
                            ask the running server for its session list (E7S5; exit 1 when none runs)
  paths [--data-dir <dir>] [--json]
                            ask the running server for its resolved paths (E7S5; exit 1 when none runs)

env: PI_CODING_AGENT_DIR (agent dir, upstream name), PI_CODING_AGENT_SESSION_DIR (session dir, upstream name), PI_OFFLINE (offline mode marker), PI_RUST_SIDECAR (sidecar entry), PI_RUST_NODE (node binary).
exit codes: 0 clean · 1 fatal (startup/config) · 2 model-script or shutdown failure · 3 degraded (sidecar crashed mid-run; built-ins kept working)
```

## Server file layout (E7S6)

The server commands (`serve`/`status`/`supervise`/`start`/`stop`/`restart`/
`list`/`paths`) keep their files in the canonical layout (E7S6 — the p4
config/data/state/cache mapping for pi-rust; the full table + the p4
divergences are in [`architecture.md`](./architecture.md) and
[`tests/e7s6-file-layout.md`](./tests/e7s6-file-layout.md)):

- **data** (`--data-dir` overrides it): the platform data root under the
  `pi-rust` family folder — `$XDG_DATA_HOME`/`~/.local/share/pi-rust`
  (Linux), `~/Library/Application Support/pi-rust` (macOS),
  `%LOCALAPPDATA%\pi-rust` (Windows). Holds `server.sock`,
  `supervisor.pid`, the server state. Created privately (0700); the home
  dir and a filesystem root are refused. An over-long socket path binds
  through a short-path symlink (POSIX; the Windows pipe name is a
  fixed-length hash).
- **config**: the agent dir (`--agent-dir` / `PI_CODING_AGENT_DIR` /
  `~/.pi/agent` — unchanged); the session store `<agent-dir>/sessions`
  stays under it.
- **state** / **cache**: mapped and reported by `pi-rust paths`
  (`state_dir`/`cache_dir`), NOT created — nothing writes there yet.

`paths` reports all four kinds + the config-path components + the store
roots + the socket + the pid-file location AS THE SERVER RESOLVES THEM
(the daemon's hold — `--data-dir` moves the data kind alone).

## One-shot input

A run without `--scenario`/`--prompt`/`--template` takes its input from the
positional args (upstream cli.md `pi [@files...] [messages...]`):

- **positional messages** — `pi-rust "hello"`; extra messages run in
  order after the first completes (upstream `runPrintMode`).
- **`@file`** — inlined into the first prompt as a
  `<file name="...">...</file>` block (text files; BOM stripped, empty
  files skipped, a missing file is a typed error); `@file` images
  (png/jpeg/gif/webp) become image attachments, and every `@file`
  contributes its `<file name="...">` marker to the prompt (upstream
  `processFileArguments`/`buildInitialMessage`). Two pi-rust caps
  diverge from upstream (which has neither): every `@file` read is
  capped at **1 MiB** (`MAX_INLINE_FILE_BYTES`, text and images alike)
  — a larger file is a typed error, not a full buffer into the prompt,
  the session file and the sidecar (a multi-GB file OOMs the process);
  and a **binary** file (a NUL byte in the first 8 KiB, the git
  heuristic; images are checked first, so they are unaffected) is a
  typed error instead of lossy replacement-char garbage.
- **piped stdin** — a non-TTY stdin with no positional message (or
  alongside `@file`s) is read whole and prepended to the first prompt
  (upstream `readPipedStdin`).

Order within the first prompt: piped stdin, then `@file` text, then the
first positional message — joined with no separator (upstream
`[stdin, fileText, message].filter(Boolean).join("")`). The same logical
input via any of the three forms produces the same transcript
(e2e: `tests/e5s12_cli.rs::e5s12_one_shot_matrix_same_transcript`).

`--` ends the flag scan, so a message may begin with `-`.

**Mode auto-selection** (upstream cli-integration.md): with a non-TTY
stdin **or** stdout and no explicit `-p`/`--mode`, print mode is
selected — `pi-rust "hello"` piped out prints the final assistant text
only; a run with no input at all also lands in print mode, failing with
its typed error (upstream `resolveAppMode` has no input condition).
A TTY stays in the TUI, and an explicit `-p`/`--mode` always wins.
Exempt: pi-rust's own headless inputs (`--prompt`, `--scenario`,
`--template` — they keep the headless NDJSON contract: event stream,
`--print-usage`, exit codes 2/3) and the metadata commands
(`--list-models`, `--list-sessions`, `--bench` — they list/measure and
exit; upstream `isPlainRuntimeMetadataCommand`).

## Session flags

- `-c, --continue`: resume the most recently modified session whose
  header `cwd` matches the current directory (upstream
  `SessionManager.continueRecent`); with none, a new session is created
  (not an error).
- `--session <path|id>`: open a session by an existing file path or by
  session id — full id, or a partial (prefix) id (upstream
  `resolveSessionPath`). v0: no cross-cwd fork offer; `--fork` names the
  explicit form.
- `--session-id <id>`: use the session with this id for the cwd —
  found → continue it; not found → create a new session carrying the id
  (a stderr warning names the case). Ids accept letters, numbers, `.`,
  `_`, `-` and must start and end with a letter or number (upstream
  `assertValidSessionId`); anything else is a typed error.
- `--session-dir <dir>`: store and look up sessions under `dir` instead
  of the default layout (flat `<timestamp>_<id>.jsonl` files, upstream
  `resolveSessionDir` behavior). Precedence: **`--session-dir` flag >
  `PI_CODING_AGENT_SESSION_DIR` env > `sessionDir` setting** (CLI > env
  > settings, the config precedence contract). `--list-sessions` and
  `-c` honor the same effective dir.
- `--no-session`: run without writing a session file (upstream:
  no session persistence at all — no file is created or resumed).
  Runtime session swaps (`/new`, `/fork`, `/clone`, RPC `new_session`,
  …) under `--no-session` are refused with a typed error: they write a
  new session file, which the contract forbids (upstream keeps
  in-memory sessions file-less across swaps too; pi-rust's swap paths
  are file-based, so they refuse instead of deriving the new file's dir
  from the `:memory:` sentinel — whose parent is the process CWD).
- `-n, --name <name>`: set the session name at start (a
  `session_info` entry; the TUI title bar and the session listing show
  it). An empty/whitespace name is a typed error raised BEFORE the
  session block — a failed run never leaves a session file behind (it
  would hijack the next `-c`, which picks the most recent by mtime).
- `--session-file <path>`: explicit session file location (WP-1001) —
  wins over everything above (it IS the file).
- `--resume <file|id>`: resume an existing session (a file path, or a
  session id — full or unique prefix). The session file is reopened in
  place: history is restored and the conversation continues.
- `--fork <file|id>`: fork a new session from an existing one: a new
  session file (new id, or the `--session-id` one when combined) with
  all entries of the source copied in, and `parentSession` = the
  original id. The original is not touched.
- `--list-sessions`: print the session listing (one JSON line per
  session) for the effective session dirs, then exit 0.

Conflicts are typed errors: `--session-id` with `--resume`/`--session`/
`--session-file`; `--no-session` with any of them; `--session-id` with
`--fork` is allowed and picks the fork's id (upstream).

## Model/provider flags

- `--api-key <key>`: the API key for THIS run only (upstream
  `setRuntimeApiKey`): it overrides the `auth.json`/env key at driver
  build and is never written anywhere. Needs a model (the fake driver
  has no key); with provider plugins it is not applied (they own their
  credentials — a note is logged). An empty/whitespace key is a typed
  parse error (it would otherwise reach the provider and fail with a
  401 at runtime); with the `fake` provider the key is ignored with a
  logged warning (the fake driver has no key seam).
- `--thinking <level>`: `off|minimal|low|medium|high|xhigh|max`. Wins
  over a `--models` pattern's `:<level>` and the settings
  `defaultThinkingLevel`; the level is pushed to the provider driver
  (wire values per the bundled catalog's `thinkingLevelMap` — e.g.
  `reasoning_effort` on the openai wire). An invalid level is a warning
  (upstream args.ts), not an error.
- `--models <patterns>`: a comma-separated startup model scope
  (upstream: "a comma-separated scope for startup and cycling"). Each
  pattern is `provider/modelId` or a bare `modelId` (matched across
  providers), with optional `*` globs (case-insensitive) and an
  optional `:<thinking-level>` suffix. Without `--model`, the settings
  default model wins only when it is in scope — otherwise the first
  scoped model is the startup model (and its level the startup level).
  v0: the scope picks the startup model only — mid-run cycling
  (`/model` over the scope) comes with the model-cycling work. A
  pattern matching no model is a typed error.
- `--list-models [search]`: print the available models (bundled catalog
  + agent-dir `models.json` + provider plugins) as the upstream column
  table (provider, model, context, max-out, thinking, images), sorted
  by provider then id, with an optional fuzzy (subsequence) search over
  `provider id`; then exit 0.
- `--provider llama`: the core-native llama.cpp provider (E5S16 —
  ADR 0007/D22; the sidecar's built-in llama hosting is removed).
  `--model` is a llama.cpp router catalog model id, or a Hugging Face
  GGUF repo (`org/repo[:QUANT]`) that the router downloads (a progress
  status line reports it). The server URL is `LLAMA_BASE_URL` (default
  `http://127.0.0.1:9931`); the optional bearer is `LLAMA_API_KEY`
  (default `local`). The wire is OpenAI chat/completions at
  `{server}/v1`. The catalog resolves at driver build — llama models are
  NOT in the frozen `--list-models` snapshot (D14). The `/llama`
  TUI manager is scoped out (the download/load progress status line
  stands in); there is no server spawn (the llama.cpp server is
  user-provided/already-running — the upstream contract).

## Resource flags

- `--system-prompt <text|path>`: replaces the default system prompt —
  an existing file path resolves to its contents (BOM stripped; a read
  failure warns and the literal value is used), anything else is the
  literal text. It REPLACES the `SYSTEM.md` discovery for the run
  (upstream `resource-loader.ts`: the CLI source wins over the
  discovered file). The `tools`/`rules` sections go with it (the custom
  preamble replaces the block it heads, upstream `customPrompt`
  semantics).
- `--append-system-prompt <text|path>` (repeatable): appends to the
  system prompt (`addendum` section) — each value resolves like
  `--system-prompt` (file or text), multiple values join with a blank
  line (upstream `agent-session.ts`). A value REPLACES the
  `APPEND_SYSTEM.md` discovery (upstream: the CLI source wins).
- `-e, --extension <path>` (repeatable): loads an extension file or
  directory — the path joins the CLI extension scope (after the
  `--extension-dir` values; the sidecar's explicit v7 list carries it).
  v0 divergence: `builtin:<name>` is a typed error (pi-rust has no
  `builtin:` loader — the built-ins load automatically; `--no-mcp` is
  the built-in MCP switch).
- `-ne, --no-extensions`: skips the project (`.pi/extensions`) and
  agent-dir (`<agentDir>/extensions`) discovery; the explicit CLI paths
  (`--extension-dir`, `-e`) still load (upstream: "Explicit -e paths
  still load"). v0 divergence: the sidecar's js/ts built-in
  (codemode) is not separately switchable yet (tool_search is
  core-native since E5S15 — it follows the MCP tool set, not the
  sidecar; llama is core-native since E5S16 — `--provider llama`).
- `--no-mcp`: disables the built-in MCP support for the run — the
  mcp.json config is not loaded at all: no servers connect, no MCP
  tools, no `/mcp` (the core hosts every MCP server itself since
  E3S5/D13, so this is complete). One corelog line records the switch.
- `--skill <path>` (repeatable): loads an explicit skill file or
  directory (the `--skill` paths always load, even under `-ns`).
- `-ns, --no-skills`: skips the skills discovery (`<agentDir>/skills`,
  `.pi/skills`); explicit `--skill` paths still load.
- `--prompt-template <path>` (repeatable): loads an explicit prompt
  template file or directory (name = file stem; the explicit paths
  always load and win name collisions, the CLI-over-discovery
  precedence).
- `-np, --no-prompt-templates`: skips the template discovery
  (`<agentDir>/prompts`, `.pi/prompts`); explicit `--prompt-template`
  paths still load (`--template <name>` resolves them).
- `--theme <path>` (repeatable): loads a theme file (name = its stem)
  or directory (its `*.json` files) for this run — the run-scoped
  themes resolve ahead of the agent-dir ones for `--use-theme`/the
  `theme` setting, and they still load under `--no-themes`. A missing
  path is a corelog warning (the skills pattern).
- `--use-theme <name[/name]>`: selects the initial interactive theme
  for this run — it wins over the `theme` setting (upstream
  `applyOverrides`); a `light/dark` pair takes its dark side (the
  WP-607 resolution). Theme selection is interactive-only (upstream:
  the override applies in interactive mode); headless runs accept and
  ignore it.
- `--no-themes`: skips the `theme` setting resolution (the built-in
  dark theme stays); explicit `--theme` paths still load.
- `-nc, --no-context-files`: skips the `AGENTS.md`/`CLAUDE.md`
  discovery (the agent-dir global file AND the ancestor walk —
  upstream `noContextFiles`: no `project_context` section).

Resource paths apply only to the current process; relative paths
resolve from the current working directory (upstream `resolveCliPaths`).

## Output and verbosity

- `--verbose`: the resolved startup configuration (agent dir, sidecar,
  model, extension counts, mode, session file) goes to the core log.
  pi-rust has no `quietStartup` setting to override — the headless
  corelog is always on; this is the extra detail the flag asks for.
- `--offline`: pi-rust startup is ALREADY network-free — the model
  catalog is the bundled snapshot (D14; there is no catalog refresh to
  disable), so `--list-models` lists the local snapshot either way.
  The flag (or `PI_OFFLINE=1/true/yes`) sets the upstream env markers
  (`PI_OFFLINE=1`, `PI_SKIP_VERSION_CHECK=1`) for child processes and
  is accepted for parity (upstream cli.md: "Equivalent to PI_OFFLINE=1").
- `--tui-mode <mode>`: `regular|fullscreen` (upstream defines it as a
  CLI flag). v0 divergence: the pi-rust TUI is fullscreen-only —
  `regular` is a warning ("using fullscreen"), an invalid value is a
  typed error.

## Export

- `--export <input> [output]`: a PRE-run metadata command (upstream
  `main.ts`: it runs right after the version check, before the mode
  resolution, the session manager and the stdin read) — exports an
  existing session file to HTML and exits. `output` is the first
  positional message (upstream `messages[0]`); omitted → the derived
  default name (`pi-rust-session-<input basename>.html` in the cwd).
  HTML-only, like upstream `exportFromFile` (the export carries no
  system prompt/tools). Prints `Exported to: <path>`; exit 0, a
  missing/invalid input file is a typed error (exit 1). Reuses the
  E5S5 export code (`src/session_io.rs`); the session loads through
  the validating `Session::load` (v1/v2 migrate).

## Auth subcommands

`pi-rust auth <command>` (upstream invocation form — the subcommand
before any option; `--offline` is accepted and filtered):

- `auth login <provider> [--api-key] [--no-browser]` (WP-1007).
- `auth logout <provider>`: removes the stored credential from
  `auth.json` (the other providers' entries are preserved; environment
  variables and `models.json` config stay). Exit 0 when nothing is
  stored (safe to repeat); exit 1 for a usage error or an unknown
  provider (the error lists the stored ids). v0 divergence: provider
  matching is exact (upstream fuzzy-matches ids/names).
- `auth check [--provider <p> | --model <m>] [--json] [--credentials]
  [--no-refresh]`: prints `ready`, `not_ready` or `invalid`; exit 0, 1
  or 2. Ready = a stored `auth.json` credential (api_key or oauth) or
  the ambient env var for the provider. `--json` writes the structured
  result (`{status, provider, reason?, authType?, credentials?}`);
  `--credentials` emits the resolved credential when ready (a failed
  resolution degrades to `not_ready`/`credential_not_available`);
  `--no-refresh` is accepted (v0: check never refreshes). A malformed
  `auth.json` is `invalid` (exit 2); an unknown provider is
  `not_ready`/`provider_not_found` (exit 1); an unresolvable `--model`
  is `invalid` (exit 2 — upstream's inner-catch path; the `--json`
  `provider` field carries the raw model string. A *usage* error exits
  1 (`Error: <msg>` on stderr, nothing on stdout), never `invalid`:
  a parse-phase failure (unknown option, wrong-kind or malformed
  `--min-expiry`) and a `validateAuthCommandArgs` failure (missing
  `--provider`/`--model`, positional junk) exit 1 and 2 respectively
  (upstream `main.ts`). A single-dash unknown option (`-z`) is an
  upstream parseArgs diagnostic rather than an unknown flag, so it
  exits 2 for check (1 for print); `--` is end-of-options — the
  remaining args are positional junk (exit 2 for check).
- `auth print-api-key [--provider <p> | --model <m>]`: prints the
  resolved API key + newline on stdout (stored credential owns the
  provider, then the env var — the `auth.rs` resolution order). An
  OAuth-configured provider is a typed error. Exit 0; errors go to
  stderr as `Error: <msg>` (exit 1).
- `auth print-bearer-token [--provider <p> | --model <m>]
  [--min-expiry <duration>]`: prints a resolved OAuth bearer token +
  newline (`--min-expiry`: `ms|s|m|h`, case-insensitive, e.g. `30m`,
  default 30m). The lifetime check is overflow-free: a `--min-expiry`
  larger than any token's life (even one whose millisecond product
  exceeds `i64::MAX`, e.g. `3000000000000h`) is a typed error, never a
  printed token.
  v0 divergences: no refresh — an expired token (or one below the
  requested minimum lifetime) is a typed error naming `auth login`;
  the core refreshes OAuth only in its kimi-coding driver build.
- `pi-rust auth` / `auth help` / `--help`: the auth help block
  (upstream `printAuthCommandHelp`), exit 0; an unknown auth command
  is `Error: Unknown auth command "<x>". ...`, exit 1.

`--model` resolves through the bundled catalog (`provider/id` or a bare
id); v0: no models.json/plugin models in the auth resolution.

## MCP subcommands

`pi-rust mcp <command>` (E5S9; upstream invocation form — the subcommand
before any option; manages the agent-dir `mcp.json`, `PI_CODING_AGENT_DIR`
 honoured, no session/model needed):

- `mcp add <server> [options] [--] <command> [args...]` / `mcp add <server>
  [options] --url <url>`: add or replace a server in the agent-dir
  `mcp.json` (created when missing; other entries and top-level keys are
  untouched). Options: `--url <url>`, `--env KEY=VALUE` (repeatable),
  `--cwd <dir>`, `--exposure <mode>` (codemode default, deferred, direct,
  hidden; `codemode-deferred` accepted), `--description <text>`, `--header
  KEY=VALUE` + `--bearer-token-env-var <NAME>` (HTTP). Exactly one of
  `--url` or a command; `--` ends the options (a command's own `--flags`
  pass through). Typed errors (exit 1): usage, bad name charset (letters,
  digits, `_`, `-` only), bad exposure, unknown option, misplaced option
  (`--env`/`--cwd` stdio-only, `--header` HTTP-only).
- `mcp remove <server>`: remove the entry; an unknown name is a typed error
  naming the configured servers (exit 1, file untouched).
- `mcp list`: connect every enabled server through the core's MCP host and
  print state, tools, and errors per server (upstream report shape:
  `name: connected, N tools (exposure)` + transport + tool list + errors).
  Exit 1 when an entry is invalid (config errors on stderr) or an enabled
  server is not connected. v0 divergences: no `--json`, no scope column,
  no project-file merge (the agent-dir file is the scoped surface); the
  mcp.json rewrite normalizes to two-space indent + sorted keys (the
  entries themselves are untouched).
- `mcp login <server>` / `mcp logout <server>`: TYPED rejections naming the
  E3S6 backlog (D17, PO 2026-11-24) — MCP OAuth sign-in is not implemented
  in pi-rust yet; exit 1.
- `pi-rust mcp` / `mcp help` / `--help`: the mcp help block, exit 0; an
  unknown mcp command is `error: Unknown mcp command "<x>".`, exit 1.

## Precedence

Precedence for the config fields this CLI touches is **CLI flag > env
var > settings.json** —

- `model`: `--model` (or the `--models` startup scope) >
  `PI_RUST_MODEL` > `defaultModel` (settings.json)
- `provider`: `--provider` > `PI_RUST_PROVIDER` > `defaultProvider`
  (settings.json)
- `sessionDir`: `--session-dir` (CLI) > `PI_CODING_AGENT_SESSION_DIR`
  (env, the upstream name) > `sessionDir` (settings.json)
- `thinking`: `--thinking` (CLI) > `--models` pattern `:<level>` >
  `defaultThinkingLevel` (settings.json)
- `api key`: `--api-key` (CLI, run-only) > env > `auth.json` (see
  `auth login`)
- `tools`: `--tools`/`-t` (CLI) > `tools` (settings.json) > defaults

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | clean exit (incl. `--list-sessions`, `--list-models`, `--bench`, `--version`) |
| 1 | fatal (startup / config / trust / session) |
| 2 | model-script or shutdown failure |
| 3 | degraded (sidecar crashed mid-run; built-ins kept working) |

The fence above is the source of truth for the exact flag list and
descriptions — `tests/cli_help.rs` compares it byte-for-byte against
the `pi-rust --help` output.
