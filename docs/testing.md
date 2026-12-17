# Testing

This document covers the test conventions around PTY acceptance tests and their harness scripts.

## PTY acceptance tests

PTY acceptance tests start the real `pi-rust` binary under a real PTY, send keystrokes, decode the escape stream into a character grid (plus per-cell SGR foreground) and assert on user-visible behaviour — things the in-crate render tests cannot capture (raw-mode key input, the actual highlight colours).

- **Rust wrappers:** `tests/tui.rs`, `tests/tui_advanced.rs` — test functions, argument wiring, assertions.
- **Harness scripts:** Python — they use the `pty` module to fork/exec the binary under a PTY and decode the stream. The repo has no Rust PTY dependency; Python is the PTY carrier for these tests.
- **Linux-only rule:** PTY scenarios hang on the macOS runners, so every PTY test is guarded with `if !cfg!(target_os = "linux") { … return; }` (pattern: the `tests/tui_advanced.rs` header). The other platforms are covered by in-crate render tests (`render_string`/buffer snapshots).

## Harness convention — scripts live in files

Harness scripts live as **real files** under `tests/harness/<name>.py` and are executed directly from the repo by the Rust test:

```rust
// repo() = env!("CARGO_MANIFEST_DIR")
let harness = repo().join("tests/harness/slash_scroll.py");
Command::new("python3")
    .args([harness.display().to_string().as_str(), /* repo, workdir, agent-dir … */])
```

**Never embed code in string constants or variables** (global AGENTS.md rule, 2026-12-16): no `r#"..."#` script bodies in Rust sources and no runtime `std::fs::write(&tmp, CONST)` of an embedded script.

Precedent: `tests/harness/slash_scroll.py`, extracted in commit `7c51c6f` (PR #264, issue #263).

## Legacy embedded harnesses (extraction tracked in #265)

Eight consts still embed Python in the Rust test sources (all pre-existing on `main` @ `435c47a`; each is written to a temp file at runtime via `std::fs::write`). Issue **#265** tracks moving them to `tests/harness/`; this table is the checklist — rows get updated when their const is extracted.

| Const | Location (main @ `435c47a`) | Target file | Status |
|---|---|---|---|
| `PYTHON` | `tests/tui.rs:14` | `tests/harness/smoke.py` | pending |
| `PYTHON_DIALOG` | `tests/tui.rs:119` | `tests/harness/dialog.py` | pending |
| `PYTHON_CMD` | `tests/tui.rs:242` | `tests/harness/cmd.py` | pending |
| `PYTHON_PANE` | `tests/tui.rs:359` | `tests/harness/pane.py` | pending |
| `PYTHON_TRUST_PROMPT` | `tests/tui.rs:609` | `tests/harness/trust_prompt.py` | pending |
| `PYTHON_TRUST_CMD` | `tests/tui.rs:718` | `tests/harness/trust_cmd.py` | pending |
| `PYTHON_MCP` | `tests/tui.rs:967` | `tests/harness/mcp.py` | pending |
| `PYTHON` | `tests/tui_advanced.rs:30` | `tests/harness/advanced.py` | pending |

Line numbers may shift once PR #264 merges — locate the consts by name.

## CI operational notes (2026-12-17)

Two repo-infrastructure issues observed during the E7 stack work. Both are operational, not product, and both have workarounds — they are recorded here because they affect how CI results are read.

### PR-level runs are not triggering on the stacked PRs (under investigation)

On the stacked PRs (#258 → #261 → #269 → #270 → #271, each based on another open PR's branch), **only the `opened` event creates a workflow run.** These events produced no run at all (checked after 15+ minutes; the check-suites API confirms no github-actions suite was ever created for the heads):

- `synchronize` — 6 attempts across #269/#270/#271 (including pushes with code changes);
- `reopened` — 2 attempts (close+reopen with an explanatory comment);
- `ready_for_review` / `convert_to_draft` — 1 attempt (the draft toggle on #271).

What was ruled out: GitHub Status was „All Systems Operational" throughout; the head updates are logged in the PR timelines (`committed` events); `ci.yml` has no `concurrency` block; `paths-ignore` cannot explain it (the stack branches' `ci.yml` carries no ignore rules, and the PR diffs contain `.rs` files); the check-suites that DO exist on the missing heads belong to **Renovate** (`app=renovate`, `status=queued`; `renovate.json` = `config:recommended`) — and Renovate touched no branch (the remote heads match the local ones). The bot token cannot read the repo's Actions permissions (403), so the cause is not visible from the agent side. `opened` fires reliably (proven by the #270 and #271 runs).

**Impact:** the stacked PRs show no PR-level checks (rollup = 0). The content is still verified by: the local gates at each head, the `opened`-triggered run (which covers the whole rebased stack), and the push-triggered run on `main` when a PR merges.

**Workarounds (pick one):** (1) check the repo's Actions settings / GitHub support; (2) replace an affected PR with a fresh one (the `opened` event fires); (3) rely on the next `opened` run and the merge-push runs.

### The Windows job hits the 25-minute timeout (suite growth)

The `test / windows-latest` job of run `50125971524` was cancelled at **exactly** the `timeout-minutes: 25` mark — the suite has grown (three new e2e binaries with generous readiness budgets on a slow Windows runner). **Recommendation:** raise the job timeout to 40 in `ci.yml` (a separate PR onto `main`; a CI-only changeset skips CI per the #267 rule — an accepted gap). Note: the earlier Windows „cancellations" on #269 happened under the timeout mark and were infra preemptions — a different phenomenon; the pattern changed once the suite outgrew the budget.