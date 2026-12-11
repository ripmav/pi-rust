# RPC mode — the `--mode rpc` command surface

`--mode rpc` speaks the upstream RPC protocol: one JSON object per line on
stdin (commands), responses and events as JSON lines on stdout. The binding
command list is the pinned upstream reference
(`upstream/packages/coding-agent/docs/rpc-commands.md`, v1.6.0) — **all 33
documented commands are accepted**; none answers `Unknown command`. The
pi-rust-only additions (`export_jsonl`, `import_session`, `share_session`,
`bug_report`) are handled alongside.

Protocol basics (identical to upstream):

- Commands: `{"id": "...", "type": "<command>", ...fields}` — `id` is echoed
  back on the response.
- Responses: `{"id", "type": "response", "command", "success", "data"?, "error"?}`.
- Events (agent runs, session changes) stream on the same stdout as
  upstream-shaped event lines (`agent_start`, `message_start`, …,
  `agent_settled`).
- `extension_ui_response` lines are accepted and ignored (RPC mode never
  emits `extension_ui_request` — core-ext dialogs are answered with the
  upstream defaults in-process).
- The command loop is SEQUENTIAL: one command is processed at a time (upstream
  processes them concurrently — the observable difference is only response
  timing for slow commands like `bash`).
- stdin EOF exits 0; SIGTERM (unix) / ctrl+c (windows) exits 143 — also
  WHILE a command handler runs (the handler is raced against the termination
  signal; the pending handler is abandoned and answers nothing).

## The 33 commands

### Prompting

| Command         | Request                                        | Response `data`                                              | Notes                                                                 |
| --------------- | ---------------------------------------------- | ------------------------------------------------------------ | --------------------------------------------------------------------- |
| `prompt`        | `message`, `images`?, `streamingBehavior`?     | `{"disposition": "started"\|"queued"\|"handled"}`            | While a run is active, `streamingBehavior` (`steer`/`followUp`) is required or the command is refused (upstream shape). |
| `steer`         | `message`, `images`?                           | `{"disposition": "queued"}`                                  | **Deviation:** no mid-turn steering in v0 — the message queues as the next sequential run. Refused with `Agent is not running` when the agent loop is dead (a prior run failed) — never a silent `queued`. |
| `follow_up`     | `message`, `images`?                           | `{"disposition": "queued"}`                                  | **Deviation:** delivered when the agent finishes — as its own sequential run. Refused with `Agent is not running` when the agent loop is dead (same as `steer`). |
| `abort`         | —                                              | —                                                            | Idle: success no-op (upstream shape). **Running: typed error** — v0 has no abort primitive (the run loop is not cancellable). |
| `clear_queue`   | —                                              | `{"steering": [], "followUp": [...]}`                        | Drains the messages still pending when the drain runs. **Deviation:** no steering/follow-up distinction (everything answers under `followUp`); while a run is in flight the response waits for the run to settle — and because queued messages run immediately after the current run, the arrays are typically empty (the messages were already dequeued as runs). |
| `new_session`   | `parentSession`? (accepted, ignored in v0)     | `{"cancelled": false}`                                       | The extension `session_before_switch` cancellation event is not wired — `cancelled` is always false (same for fork/clone/switch). |

### State

| Command         | Request | Response `data`                                                  | Notes                          |
| --------------- | ------- | ---------------------------------------------------------------- | ------------------------------ |
| `get_state`     | —       | `RpcSessionState` (model, thinkingLevel, isStreaming, isCompacting, steeringMode, followUpMode, sessionFile, sessionId, sessionName, autoCompactionEnabled, messageCount, pendingMessageCount) | `sessionFile` omitted for in-memory sessions; `sessionName` omitted when unset; `model` is the registry definition when catalogued, else `{id, provider}`. **Deviation:** `pendingMessageCount` is always 0 (the queue is not introspectable outside `clear_queue`). |
| `get_messages`  | —       | `{"messages": [...]}`                                            | The projected transcript (no system message — pi-rust builds it per run). |

### Model

| Command                | Request                        | Response `data`                                          | Notes                                            |
| ---------------------- | ------------------------------ | -------------------------------------------------------- | ------------------------------------------------ |
| `set_model`            | `provider`, `modelId`          | the full `Model` object                                  | The same cascade as the sidecar/core-ext paths (models.json owners, plugins, registry, extension models). Unknown model: `Model not found: <provider>/<modelId>`. |
| `cycle_model`          | —                              | `{"model", "thinkingLevel", "isScoped": false}` or `null` | Cycles the registry order (provider/id key order — the order `get_available_models` lists). `null` data for a one-model registry. An active model that is not in the registry (extension-registered) cycles onto the FIRST model, as upstream's `getNextCycleIndex(-1, ...)` does. **Deviation:** `isScoped` is always false (v0 has no scoped models). |
| `get_available_models` | —                              | `{"models": [Model, ...]}`                               | The effective registry (bundled catalog + models.json extras + provider plugins). |

### Thinking

| Command                          | Request   | Response `data`            | Notes                                                            |
| -------------------------------- | --------- | -------------------------- | ---------------------------------------------------------------- |
| `set_thinking_level`             | `level`   | —                          | Clamped to the model's levels (upstream `setThinkingLevel` clamps instead of failing). Levels: `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. |
| `cycle_thinking_level`           | —         | `{"level"}` or `null`      | `null` when the model does not support thinking.                 |
| `get_available_thinking_levels`  | —         | `{"levels": [...]}`        | The port of upstream `getSupportedThinkingLevels`: `!reasoning` -> `["off"]`; a reasoning model exposes the base five, plus `xhigh`/`max` only when `thinkingLevelMap` maps them. |

### Queue modes

| Command               | Request  | Response | Notes                                                                                     |
| --------------------- | -------- | -------- | ----------------------------------------------------------------------------------------- |
| `set_steering_mode`   | `mode`   | —        | `all` / `one-at-a-time`. Stored + reported by `get_state`. **Deviation:** v0 delivers queued input sequentially (no mid-turn steering), so the mode does not change delivery yet. |
| `set_follow_up_mode`  | `mode`   | —        | Same (the mode is stored + reported; delivery is the fixed sequential queue).             |

### Compaction

| Command               | Request                 | Response `data`                                                                 | Notes                                                            |
| --------------------- | ----------------------- | -------------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| `compact`             | `customInstructions`?   | `{"summary", "firstKeptEntryId", "tokensBefore", "estimatedTokensAfter", "usage"?, "details"}` | Queues through the agent loop (serialized with any in-flight run). Too-small session: `Nothing to compact (session too small)`; already compacted: `Already compacted` (upstream typed errors). **Deviation:** no `compaction_start`/`compaction_end` events in RPC mode (the response carries the outcome); `usage` carries the four counters + `totalTokens` (no cost breakdown — not persisted). |
| `set_auto_compaction` | `enabled`               | —                                                                                | The runtime switch — the auto-compaction trigger honors it from the next run; `get_state` reports it. |

### Retry

| Command           | Request    | Response | Notes                                                                 |
| ----------------- | ---------- | -------- | --------------------------------------------------------------------- |
| `set_auto_retry`  | `enabled`  | —        | **Typed error:** auto-retry is not supported in v0 (no agent-level retry — the provider HTTP layer has a fixed 2-attempt retry that is not toggleable). A stored flag would be a silent no-op. |
| `abort_retry`     | —          | —        | **Typed error:** no retry is in progress in v0 (no agent-level retry). |

### Bash

| Command       | Request                                    | Response `data`                                                  | Notes                                                                                     |
| ------------- | ------------------------------------------ | ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| `bash`        | `command`, `excludeFromContext`?           | `{"output", "exitCode", "cancelled", "truncated", "fullOutputPath"?}` | Runs the bash tool through the existing executor (session env included). **Deviation:** no `BashExecutionMessage` — the output is returned to the client but does NOT enter the next prompt's model context (`excludeFromContext` is accepted but moot); no `bash_execution_update` streaming events (the response carries the final result); the command loop is blocked while the command runs — SIGTERM/ctrl+c still exits (see protocol basics). |
| `abort_bash`  | —                                          | —                                                                | Success no-op. **Limitation:** v0 runs bash inline (the sequential loop), so an `abort_bash` line can only arrive when no bash is running; a long-running bash cannot be interrupted by a later command. |

### Session

| Command                   | Request          | Response `data`                                | Notes                                                              |
| ------------------------- | ---------------- | ---------------------------------------------- | -------------------------------------------------------------------- |
| `get_session_stats`       | —                | `SessionStats` shape                           | Identity + full-entry counts/tokens/cost + `contextUsage` (omitted without a context window). |
| `export_html`             | `outputPath`?    | `{"path"}`                                     |                                                                    |
| `switch_session`          | `sessionPath`    | `{"cancelled": false}`                         | Loads the file (validated; v1/v2 migrate on load) and swaps onto it. Blocked while a run is in flight (typed error — v0 has no abort primitive). |
| `fork`                    | `entryId`        | `{"text", "cancelled": false}`                 | The entry must be a user message (else the upstream typed error).   |
| `clone`                   | —                | `{"cancelled": false}`                         | The whole-copy sibling at the current position.                     |
| `get_fork_messages`       | —                | `{"messages": [{"entryId", "text"}, ...]}`     |                                                                    |
| `get_entries`             | `since`?         | `{"entries": [...], "leafId"}`                 | Append-order entries (pre-compaction history + abandoned branches included). `since` is a durable entry-id cursor; an unknown id: `Entry not found: <since>`. |
| `get_tree`                | —                | `{"tree": [...], "leafId"}`                    | Nodes `{entry, children, ...}`.                                     |
| `get_last_assistant_text` | —                | `{"text"}` (`null` when none)                  | The last assistant message WITH text. **Deviation:** a normally-ended empty-text assistant message is not kept as an empty `""` reply (upstream's stopReason rule). |
| `set_session_name`        | `name`           | —                                              | Empty name: the upstream typed error.                               |

### Messages / commands

| Command         | Request | Response `data`                          | Notes                                                                              |
| --------------- | ------- | ------------------------------------------ | ------------------------------------------------------------------------------------ |
| `get_messages`  | —       | `{"messages": [...]}`                      | (see State)                                                                         |
| `get_commands`  | —       | `{"commands": [{name, description, source, sourceInfo}, ...]}` | Extension commands (the bridge registry), prompt templates (discovered on demand — the `--prompt-template`/`--no-prompt-templates` CLI flags are not part of the RPC surface) and skills (`skill:` prefix). `sourceInfo` is best-effort: the bridge command registry carries no path/scope. |

## pi-rust-only additions (not upstream commands)

| Command         | Request     | Response `data`                                        |
| --------------- | ----------- | ------------------------------------------------------ |
| `export_jsonl`  | `outputPath`? | `{"path}` — the upstream `serializeSessionBranch` shape (the TUI `/export` half). |
| `import_session` | `path`     | `{"sessionId", "sessionFile", "name", "cancelled": false}` — validates + auto-migrates, swaps to the imported copy. |
| `share_session` | —           | `{"dir", "files", "note"}` — the local part of upstream `shareSession` (no hosted upload). |
| `bug_report`    | `hint`?     | `{"path", "id"}` — the local part of upstream `reportBug` (no upload). |

## Verification

- `tests/rpc.rs` `e5s3_all_33_commands_no_unknown_command` — every documented
  command over the raw wire; no `Unknown command`.
- `tests/rpc.rs` `e5s3_upstream_rpc_client_drives_all_commands` — the
  UNMODIFIED upstream `RpcClient` (pinned dist) drives every command with
  per-command shape assertions.
- `tests/fixtures/rpc-diff.mjs` — the protocol diff vs the pinned upstream
  CLI (identical mock provider, identical command script; the documented v0
  event divergences are harness exceptions — see the harness header).
- `docs/tests/rpc.md` — the test matrix.