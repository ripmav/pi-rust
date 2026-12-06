# E5S5 slice 1 — manual `/compact` (usability audit 2026-12-03 §2.B)

**Tier:** L (multi-file feature slice with acceptance criteria)
**Status:** in progress — implementer pass done by the orchestrator session directly
(qwen3.8-27b via pi); review rounds per dev-cycle.
**Epic:** [E5S5](../../epics.md) — this slice delivers the `/compact` acceptance bullet
("runs the existing auto-compaction path on demand … and reports the outcome in the
transcript"); the remaining E5S5 commands (`/new`, `/tree`, `/fork`, `/clone`, `/name`,
`/import`, `/export`, `/share`, `/bug`, stats) stay backlog on the story.

## Goal

An interactive (TUI) user can type `/compact [instructions]` and the core runs the
existing compaction path on demand — no threshold gate — persisting an upstream-shaped
`CompactionEntry` and reporting the outcome as a transcript system line. Works on real
provider models and in fake-model runs; refused compactions report why.

## Scope (binding — the completeness review checks exactly this)

1. **TUI command** (`src/tui/mod.rs`): `/compact [instructions]` dispatches to
   `TuiAction::Compact(Option<String>)` (no longer "not supported in v0"); unknown
   other built-ins still report "not supported in v0".
2. **Core on-demand path** (`src/agent.rs`): a new `Item::Compact(Option<String>)`
   consumed by the agent loop; `compact_on_demand` runs
   `prepare_compaction` (no `should_compact` gate) + the existing `run_compaction`
   with `reason = "manual"` (auto path keeps `"threshold"`); optional instructions
   appended to the summarization prompt (`Additional focus: …` — upstream
   `customInstructions`); the outcome (done / already compacted / too small / failed) is a
   TUI `system` event rendered as a transcript system line.
3. **Driver** (`src/agent.rs`): the summarization call uses the active provider on
   real runs; fake-model runs (no provider) get an echo-mode fake driver, so
   `/compact` works deterministically in scripted/fake runs (the auto path's
   scripted runs are unchanged).
4. **Entry shape** (`src/session.rs`): the `CompactionEntry` gains an additive
   `reason` field (`"manual"` / `"threshold"`); existing consumers ignore it.
5. **TUI event surface** (`src/tui/mod.rs`, `src/tui/terminal.rs`, `src/cli.rs`):
   the new `TuiAction::Compact` is bridged from the TUI to the agent loop; the
   existing `system` TUI event renders transcript lines.
6. **Tests**: unit — TUI routing (no-arg + with instructions) + outcome rendering;
   e2e — `/compact` on a fake run compacts (compaction entry with `reason=manual`,
   transcript projects summary + kept tail), a second `/compact` reports
   "already compacted", too-small sessions report "nothing to compact".
7. **Docs**: README (the `/compact` command), epics.md E5S5 slice tracking,
   audit doc §2.B status.

## Out of scope (explicit)

- The other E5S5 commands (`/new`, `/tree`, `/fork`, …) — later slices.
- `session_before_compact` / `session_compact` extension-event changes (they already
  fire with the reason; no new event kinds).
- Compaction replay into provider requests (signature-carrying replay stays E5S13).

## Acceptance

- [ ] `cargo test --workspace` green (all suites, linux local; CI: ubuntu/macos/windows).
- [ ] clippy no new warnings; rustfmt clean.
- [ ] TUI: `/compact` and `/compact <ins>` route to the core; outcome visible in the
      transcript; other built-ins still "not supported in v0".
- [ ] A fake-model e2e run: compaction entry with `reason=manual` lands; the
      transcript projects to summary + kept tail; second `/compact` →
      "already compacted"; empty/small session → "nothing to compact".
- [ ] Review verdicts (dev-cycle tier L): completeness COMPLETE + bug review clean
      (or accepted residual risk, documented below).

## Task log

| Round | Role | Result |
|-------|------|--------|
| 0 | implementer (orchestrator session, qwen3.8-27b via pi) | implementation + unit/e2e tests written; local gates green |
| 1 | completeness reviewer (fresh subagent, read-only) | INCOMPLETE → 3 gaps (too-small test + kept-tail assertion; 6 new clippy sites; out-of-scope `list` hunk) — all fixed (commit f570d46 + bf625d7 nits) |
| 2 | completeness reviewer (fresh subagent, read-only) | COMPLETE (all round-1 gaps verified closed with evidence) |
| 1 | bug reviewer (fresh subagent, read-only) | 2 MED bugs — (1) failed /compact emitted a false "compact: done" when an older compaction entry existed (success detection was a no-op: every entry has a timestamp); (2) a failed /compact reported no outcome in the transcript (no failure branch, no TUI arm for compaction_failed) — unified fix: `run_compaction` now returns the failure reason, `compact_on_demand` gates the done line on a genuinely new entry (count delta) and emits `compact: failed — {err}` otherwise; regression test `e5s5_compact_failure_reports_failure_not_done` (dead-endpoint provider + old entry → failed line, no false done, no new entry) |
| 2 | bug reviewer (fresh subagent, read-only) | 1 LOW bug — a false "compact: failed" when an in-process FFI core-ext appends an entry from its session_compact handler (the done-line gate checked `last()`): fixed with range-based detection (a compaction entry anywhere in the appended range); regression test `e5s5_compact_outcome_range_based_with_trailing_ext_entry`. Residual risk accepted (documented): no third bug round — the fix is the reviewer's suggested minimal change, both regression tests + the full workspace suite green, and the edge requires a core-ext subscribing to session_compact (none shipped) |
