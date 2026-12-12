# The in-process embedding SDK (E5S14 / WP11)

A program embeds an agent session **in-process** — the Rust counterpart of
the upstream TypeScript SDK's `createAgentSession` (upstream `docs/sdk.md`;
D20: full RPC/SDK/CLI parity is a product goal). No spawned pi-rust
process, no RPC transport: [`create_session`] builds the same `Core` the CLI
drives, runs it on tokio tasks inside YOUR process, and hands you a typed
event stream plus the prompt/steer/abort/model/tool/session surface.

The SDK is a thin layer over the existing core — no fork of the agent loop.
The one seam it adds is the in-process custom-tool registry
([`CustomTool`] — upstream `customTools`). The RPC transport
([rpc.md](rpc.md)) is unchanged; the SDK is its in-process counterpart, not
a client of it.

Everything needs a **tokio runtime** (the session runs on spawned tasks).
The surface is `pi_rust::sdk` on the `pi-rust` lib target (the crate layout
choice — and why — is in the E5S14 PR body).

## Quickstart

The example is a **real test**: `docs_example_minimal` in
[sdk-e2e/tests/sdk_e2e.rs](https://github.com/ripmav/pi-rust/blob/main/sdk-e2e/tests/sdk_e2e.rs)
runs this exact code with assertions — `cargo test -p sdk-e2e` is its
executable proof.

```rust
use pi_rust::sdk::{create_session, SessionOptions};

#[tokio::main]
async fn main() -> Result<(), pi_rust::sdk::Error> {
    // A scripted fake model keeps the example runnable without credentials;
    // drop `model_script` and pass
    // `model: Some(("openai".into(), "gpt-4o".into()))` (with a credential
    // in the agent dir) for a live model.
    let mut session = create_session(SessionOptions {
        model_script: vec![serde_json::json!({"text": "The quick brown fox."})],
        ..SessionOptions::default()
    })
    .await?;

    let mut events = session.events();
    session.prompt("Say something.").await?;

    let mut deltas = String::new();
    while let Ok(event) = events.try_recv() {
        if let Some((_, delta)) = event.text_delta() {
            deltas.push_str(delta);
        }
    }
    println!("{deltas}");
    println!("{}", session.last_assistant_text().unwrap_or_default());

    session.dispose().await;
    Ok(())
}
```

(`deltas` prints `The quick brown fox.` — the scripted turn.)

## Sessions: create, resume, dispose

| Call | Upstream | Notes |
|---|---|---|
| `create_session(opts)` | `createAgentSession(options)` | `opts.session_file`: a NEW persistent session at that path (the file must not exist) — `None`: an in-memory session |
| `resume_session(path, opts)` | the session manager's open/continue | reopens a persisted session; `opts.session_file` is ignored |
| `session.dispose().await` | `session.dispose()` | stops the agent loop after the queued runs drain (v0 has no abort — a run in flight completes), waiting up to 10 s; pending `prompt()` calls resolve with `Error::NotRunning`. Dropping the session stops it best-effort |

`SessionOptions` (the upstream options subset in scope):

| Option | Upstream | Default |
|---|---|---|
| `cwd` | `cwd` | the host process's current dir |
| `agent_dir` | `--agent-dir` | `PI_CODING_AGENT_DIR`, else `~/.pi/agent` |
| `session_file` | — (the manager's file) | `None` = in-memory |
| `model` | `model` | the `fake` test model |
| `thinking_level` | `thinkingLevel` | unset (`"off"`) |
| `tools` / `exclude_tools` / `no_tools` / `no_builtin_tools` | `tools` / `excludeTools` / `noTools` / `noBuiltinTools` | the upstream-four built-ins + all extension-class tools |
| `project_trusted` | the trust resolution | `false` — the embedder decides |
| `model_script` | a model-runtime override (the test double) | empty = the echo driver |

v0 note on `cwd`: it records the workspace in the session (header, session
grouping) — context discovery and the `bash` tool follow the **host
process's** working directory (process-global state is not safe to swap per
session).

## Prompting: prompt, steer, follow_up, abort

- `session.prompt(text).await` — sends the message and **resolves when the
  run settles** (upstream: after the run completes, including automatic
  retries). A failed run answers `Error::Run` with the stream's
  `errorMessage`. While a run is in flight it refuses with `Error::Busy` —
  upstream semantics: a prompt without an explicit streaming behavior
  refuses rather than guesses; use `steer`/`follow_up` instead.
- `session.steer(text)` / `session.follow_up(text)` — queue the message
  (disposition "queued"). v0 delivers queued input as **sequential runs** —
  there is no mid-turn steering (the documented deviation,
  [rpc.md](rpc.md)); both queue identically.
- `session.abort()` — v0 has **no abort primitive** (the run loop is not
  cancellable): while a turn is in flight it answers
  `Error::Unsupported` (the same typed error the RPC surface reports);
  while idle it is a no-op.

## The event stream

`session.events()` hands out the typed `AgentEvent` stream (exactly once —
call it before prompting; events buffer until received). It mirrors the
NDJSON/RPC wire shapes ([rpc.md](rpc.md)); anything the mirror does not
cover yet arrives as `AgentEvent::Other` (the raw value) — forward-compatible.

| Variant | Wire shape |
|---|---|
| `AgentStart` / `TurnStart` | `agent_start` / `turn_start` |
| `MessageStart { message }` / `MessageEnd { message }` | `message_start` / `message_end` |
| `MessageUpdate { assistant_message_event }` | `message_update` — the raw assistant-message event |
| `ToolCall { id, name, args }` | `tool_execution_start` |
| `ToolCallUpdate { id, name, partial_result }` | `tool_execution_update` |
| `ToolResult { id, name, is_error, result, duration_ms }` | `tool_execution_end` |
| `TurnEnd { message, tool_results }` | `turn_end` |
| `AgentEnd { messages, will_retry }` | `agent_end` |
| `AgentSettled { aborted }` | `agent_settled` — the run's end gate; `prompt()` resolves on it |
| `Other(value)` | anything else |

`event.text_delta()` extracts the `Some((content_index, delta))` convenience
shape from a `message_update` carrying `text_delta`. A failed run's
`MessageEnd` carries `stopReason: "error"` + `errorMessage`.

The full sequence test (message deltas, tool_call, tool_result, turn end in
order) is `full_session_tool_call_runs_in_process` in the e2e — the same
run also proves the **in-process** guarantee: the registered tool executor
records `std::process::id()` into a marker file, and the test asserts it
equals the test process's pid — a spawned pi-rust binary would record its
own pid instead.

## Model + thinking-level selection

- `session.set_model(provider, model_id)` — the same apply path the RPC
  `set_model` uses: registry validation + credential resolution from the
  agent dir (`auth.json` / env). Unknown model / missing credential →
  `Error::Config`. Creation-time selection: `SessionOptions::model`.
- `session.model() -> (Option<String>, Option<String>)` — the active
  `(provider, id)`.
- `session.set_thinking_level(level)` / `session.thinking_level()` — v0
  applies the level as given (no clamping to the model's supported levels —
  the RPC surface clamps; documented deviation). Creation-time:
  `SessionOptions::thinking_level`.

## Tools: registration + selection

- `session.register_tool(CustomTool { name, description, parameters, execute })`
  — upstream `customTools`: the agent loop executes the tool through the
  normal pipeline (the `tool_call` hooks, permission checks,
  tool_call/tool_result events) and declares it to the model on the next
  request. A duplicate name refuses with `Error::Config`; a name matching a
  built-in shadows it (upstream override semantics). The executor returns a
  `CustomToolResult { text, is_error }` — v0 executors are **synchronous**
  (a blocking tool occupies the agent task's worker thread; upgrade path:
  the boxed-future executor the `ModelDriver` uses).
- `session.active_tool_names()` — the model-visible names (upstream
  `getActiveToolNames()`), under the startup selection: a plain `tools`
  allowlist keeps unlisted extension-class tools (custom tools included)
  inactive — they must be listed; `exclude_tools` removes them from the
  registry; `no_tools` empties everything (built-ins and custom tools
  alike).

## Session export

`session.export(ExportFormat::Jsonl | ExportFormat::Html, path)` — the
upstream `/export` shapes (the RPC `export_jsonl`/`export_html`);
`path: None` = the store's default location. Resume + export are exercised
by `session_resume_and_export` in the e2e.

## In-process guarantee + what is NOT in the SDK (v0)

The e2e ([sdk-e2e/tests/sdk_e2e.rs](https://github.com/ripmav/pi-rust/blob/main/sdk-e2e/tests/sdk_e2e.rs),
matrix: [tests/sdk_e2e.md](tests/sdk_e2e.md)) is an external consumer of the
lib target — it links `pi-rust` and never spawns the binary; the pid marker
above pins that at runtime.

Documented v0 deviations and gaps (all mirroring the RPC surface):

- no abort primitive (typed error while running),
- no mid-turn steering (queued sequential runs),
- no thinking-level clamping,
- synchronous custom-tool executors,
- Rust-only run: no sidecar/extension peers, no MCP servers, no skill
  discovery (the `BridgeClient::dead` path of WP-1210),
- context discovery + `bash` follow the host process's cwd.

The test matrix is [tests/sdk_e2e.md](tests/sdk_e2e.md); the story is
E5S14 in [epics.md](epics.md).