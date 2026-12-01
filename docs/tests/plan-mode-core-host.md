# plan-mode core extension — dlopen test host (the deep-API reference)

Test files: `core-ext/plan-mode/tests/host.rs` (integration,
`dlopen`s `libplan_mode.so` — the `core-ext/plan-mode` cdylib — and
drives it as the host through the core-target ABI across THREE full
init cycles; the same cdylib's unit suite — the original's
`plan-mode-utils.test.ts` + `plan-mode-extension.test.ts` matrices 1:1
(all 43 upstream cases: 39 in `patterns.rs`, 4 in `lib.rs`) plus 9
port-specific pins (52 units total) — runs in-crate. The host test is
the ONLY one that dlopens the real cdylib through the entry symbol)
Issue: WP-1216
(`docs/roadmap/m12-rust-extension-platform/wp-1216-port-plan-mode-guide.md`)

| ID   | Scenario                                                        | Input / setup                                                                                                                                          | Expected result                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | Test name                                             |
| ---- | ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------- |
| H-01 | Cycle 1 — the `--plan` flag flow, fresh session (plan → execute → all done) | TUI seed (`activeTools: read/bash/edit/write`) + scripted `get_flag("plan") = true`; events: `session_start` (no entries), `tool_call` ×3 (`ls -la`, `rm x`, `edit`), `before_agent_start` (user + custom-triggered), `context_with_system` (3 messages), `agent_end` (the plan), `turn_end` ×2 (`[DONE:1]`, prose), `agent_end` (all complete); scripted `ui.select` answer `"Execute the plan (track progress)"` | the registration surface byte-parity: events `[tool_call, context_with_system, before_agent_start, turn_end, agent_end, session_start]`, commands `plan` (desc `Toggle plan mode (read-only exploration)`)/`todos`, flag `plan` (boolean, default false), shortcut `ctrl+alt+p`; fresh `session_start` enables plan mode — `set_active_tools` the plan set (`read/bash/grep/find/ls/questionnaire`), NO `append_entry` (the restore never persists), `setStatus "⏸ plan"` + `setWidget` (null lines); the allowlist: `ls -la` passes (null result), `rm x` blocked with the original's exact reason `Plan mode: command blocked (not allowlisted). Use /plan to disable plan mode first.\nCommand: rm x`, `edit` never blocks; the user run's `before_agent_start` injects the `plan-mode-context` message (`display: false`, starts `[PLAN MODE ACTIVE]`), the custom-triggered run skips it; plan-mode-ON `context_with_system` is unfiltered; the plan `agent_end` — the select dialog (title `Plan mode - what next?`, the three original options), the execute branch restores the snapshot set (`read/bash/edit/write`), persists the executing state, sends the `plan-todo-list` card (`followUp`, display, starts `**Plan Steps (2):**`) + the `plan-mode-execute` marker (`triggerTurn: true`, `followUp`, starts `Execute the plan.`, contains `Start with: First step here`), footer `📋 0/2` + widget `☐` lines; `turn_end [DONE:1]` marks step 1 (footer `📋 1/2`), the prose turn marks step 2; the final `agent_end` sends the `plan-complete` card (`nextTurn`, no `triggerTurn`, display, byte-exact `**Plan Complete!** ✓\n\n~~First step here~~\n~~Second step here~~`) + the cleared state (`executing: false`, empty todos) | `dlopen_host_drives_the_plan_mode_extension` |
| H-02 | Cycle 2 — the resume re-scan (the post-execute-marker completion scan) | a FRESH init (same cdylib, TUI seed, NO `--plan`); `session_start` (reason `resume`) carrying: the `plan-mode` entry (executing, step 1 complete / step 2 not), a `[DONE:1]` assistant message BEFORE the marker (stale — must not count), the `plan-mode-execute` marker, a post-marker `Step 2 finished` assistant message; then `agent_end` (one `All steps complete` message) | NO `set_active_tools` (the restored state is not enabled), NO `append_entry` (the restore never persists); the re-scan counts only POST-marker messages: step 2 completes from the prose phrasing — status `📋 2/2` + widget `☑` lines for both steps; the executing `agent_end` sees all complete → sends the `plan-complete` card (`nextTurn`) and persists the cleared state (`executing: false`, empty todos) | `dlopen_host_drives_the_plan_mode_extension` |
| H-03 | Cycle 3 — the resumed plan mode + the "Refine the plan" editor path | a FRESH init (TUI seed, no flag); `session_start` (reason `resume`) carrying one `plan-mode` entry (`enabled: true`, empty todos, `toolsBeforePlanMode: read/bash/edit/write`); then `agent_end` with a fresh plan message (`Plan:\n1. Alpha step one\n2. Beta step two`); scripted dialog answers `"Refine the plan"` then `"make it faster"` | the restore re-applies the plan tools from the RESTORED snapshot (`set_active_tools` with `read/bash/grep/find/ls/questionnaire` on `session_start`, before any other event); the plan `agent_end` opens the select AND the editor (title `Refine the plan:`) — the refine branch sends the `plan-todo-list` card (`followUp`) + the refined user message `make it faster` (`followUp`, no `customType` — no run) and persists the state with `enabled: true`, `executing: false` (plan mode stays ON, not executing) | `dlopen_host_drives_the_plan_mode_extension` |

The in-core e2e (loading through the real core binary) is
`tests/core_ext.rs`' PM-01..PM-03 (`docs/tests/core_ext.md`): the
`--plan` flag + allowlist + the REAL `set_active_tools` target
(`merged_tool_defs` filters the model's tool declarations), the
`--command plan` toggle (the real command dispatch), and the
session-entries resume → the `plan-complete` card persisted through
the real `send_message` host target.

The A/B baseline (the unmodified TS original) stays
`tests/extension_bridge.rs`' `plan_mode_command_end_to_end` —
untouched by this WP and green in the WP run.

Documented deltas the host test does NOT assert (the strings stay
byte-identical): `theme.fg`/`strikethrough` are identity (no theme
channels over the ABI), `setWidget` is recorded but not rendered (no
widget area — the status footer carries the progress), and
`deliverAs: "followUp"` is satisfied by immediate persistence (all
plan-mode callers send at `agent_end`, run already done — the
transcript order is identical).
