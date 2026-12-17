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