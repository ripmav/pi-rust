# E7S2 Server daemon (p4 server architecture — the daemon slice)

Test files: `tests/e7s2_server_daemon.rs` (+ the in-crate unit suite in
`src/server_cli.rs` `mod tests` — their homes; rows S-06…S-11 cross-reference
them)
Issue: E7S2 (`docs/epics.md` — Epic E7, Milestone M18; ADR 0008 D24/D25;
design defaults D27–D29 in `docs/decisions-open.md` — open, assumed until
decided; scoping report `docs/parity/2026-12-15-p4-scoping.md`; branch
`feat/e7s2-server-daemon`, PR pending)

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| S-01 | e2e serve-in-background, status answers               | the built binary's `serve` as a test-managed child (foreground per D29 — no PTY, plain stdio, cross-platform); 2 session files pre-written into the agent-dir store; ready-wait polls `status --json` | the status payload carries every documented field (`version` = the crate version, `pid` = the child's, `uptime_s` ≥ 0, `data_dir`/`agent_dir`/`store_path` = the given dirs, `store_roots`, `session_count` = 2); `ping` answers over the real channel (`{"pong": true, "pid": …}` — the library client drives it); the human print starts with `running` and carries the pid + the `sessions` row | `e2e_serve_answers_ping_and_status` (linux + macos + windows — the story's acceptance e2e) |
| S-02 | The lock: a second `serve` refuses while the first runs | the S-01 server running; a second `serve` on the same data dir                                          | exit 1 (the repo convention), the refusal names it (the p4 "already runs" shape); the first server keeps answering (`status` still ready)   | `e2e_second_serve_fails_while_the_first_runs`      |
| S-03 | The lock: a killed server's stale lock is cleaned up  | the S-01 server KILLED (no handlers run); the next `serve` takes over the SAME data dir                | POSIX: the killed holder's socket file stays stale, then the next take cleans it up (the E7S1 threshold path) and the new server answers; Windows: the kernel freed the pipe's name at process exit — the next take simply succeeds (no stale state exists) | `e2e_killed_server_lock_is_cleaned_up` (the POSIX stale assertions are `#[cfg(unix)]`) |
| S-04 | The graceful shutdown releases the lock (POSIX)       | the S-01 server running; `kill -TERM` to the child                                                      | the child exits clean (0); the socket file is GONE (the graceful shutdown released it); the next `serve` takes over the same dir and answers | `e2e_sigterm_releases_the_lock` (`#[cfg(unix)]` — Windows has no SIGTERM; the graceful release is unit-tested, S-09) |
| S-05 | The client: no server → "not running"                 | `status --data-dir` against a data dir with no server                                                   | the clear "server not running" error on stderr, exit 1 (the `NobodyHeld` mapping)                                                           | `e2e_status_without_a_server_is_not_running`       |
| S-06 | Unit: the status payload shape + the ping echo        | `src/server_cli.rs` `mod tests` — a `DaemonHold` over real session files (written through the v3 `Session::create`) | `ping` answers `{"pong": true, "pid": …}`; the `status` payload carries every documented field with the right shapes/values (`version`, `pid`, `uptime_s`, `data_dir`, `agent_dir`, `store_path` = the primary root, `store_roots`, `session_count`); an unknown command (`restart`) answers the typed unknown-command error (the control surface stays E7S5) | `the_status_payload_has_the_documented_field_set` |
| S-07 | Unit: the store is read on demand (D26b)              | a hold over an empty store; a session file written afterwards                                           | `session_count` follows the store (0 → 1) — JSONL v3 on disk is the source of truth; no store handle to keep in sync                        | `the_session_count_follows_the_store`              |
| S-08 | Unit: the status client's human print                 | `format_status_human` over a payload (and over a missing-field payload)                                 | the p4 shape: `running` + aligned rows (version/pid/uptime/data dir/agent dir/store/sessions); the `store roots` row only with > 1 root; a missing field renders as `-` (visible, not hidden) | `the_status_client_formats_human_readable`         |
| S-09 | Unit: the lock-error path + the graceful release      | `src/server_cli.rs` `mod tests` — a taken channel; a second take; a served channel that is stopped + released | the second take sees `Take::Held` and the serve-path refusal message names the data dir ("already runs"); stop → the serve loop ends → release removes the lock (POSIX: the socket file is gone; Windows: the pipe's name is free for the next take) | `a_second_serve_sees_the_held_channel` + `the_graceful_shutdown_releases_the_lock` |
| S-10 | Unit: the argument parsing                            | `parse_serve_args` / `parse_status_args`                                                               | serve: `--data-dir`/`--agent-dir`/`--session-dir` captured; status: `--data-dir`/`--json`; `--help` → the help sentinel; an unknown argument and a missing value are typed errors | `the_argument_parsing_covers_the_surface`          |
| S-11 | The CLI help stays byte-exact                         | `tests/cli_help.rs` (existing) — `pi-rust --help` vs the `docs/cli-reference.md` fence                  | the `serve`/`status` subcommand rows are in both, byte for byte (the USAGE + the fence updated in lockstep)                                 | `cli_reference_matches_help_output` (existing)     |
| S-12 | Unit: overlapping store roots don't double the count | `src/server_cli.rs` `mod tests` — the serve() root construction (`listing_roots` + the daemon's `dedup_store_roots`) with a custom `sessionDir` pointing at the default root (the same path; a trailing-slash variant; a symlink to it, POSIX) — plus a genuinely different root and a non-existent root | one root survives each overlap (the default first — the primary `store_path`), `session_count` = the real number (2, not 4); a distinct root is kept (2 + 1 = 3 — no over-dedup); a non-existent root keeps its original spelling (the listing skips it — the count is unaffected) | `overlapping_store_roots_do_not_double_the_session_count` |

Notes:

- **Windows runtime verification**: the Windows-specific surface of this
  story is minimal — the graceful-shutdown waiter (`tokio::signal::ctrl_c`,
  the "signal" feature already enabled) + the S-09 Windows branch, both on
  the E7S1-verified pipe API. A ctrl-c registration *error* must not read
  as the shutdown signal: the waiter `.expect`s it (mirroring the POSIX
  `.expect` posture — a contained stopper-task panic; the daemon keeps
  serving) instead of swallowing it as if ctrl-c had arrived. The `cargo
  check/clippy --target x86_64-pc-windows-msvc` cross-check is NOT
  repeatable on this
  aarch64 host (aws-lc-sys's C build needs a Windows-capable toolchain —
  the BASE commit fails the same way, verified; a pre-existing host
  limitation, not an E7S2 regression). CI's Windows runner is the first
  runtime pass for the pipe-path daemon (the same posture E7S1 recorded).
- **Key proof deferred** (carried from E7S1): p4's `local-pipe.ts` holder
  key/nonce proof (anti name-squat by another user) stays deferred
  (E7S6 candidate); the trust model = the OS user is unchanged. A squatted
  pipe name is reported as `Take::Held` (p4 reports the same).
- **Determinism on loaded CI runners**: the e2e ready-wait polls `status`
  for up to 30 s (the serve child's cold start is a process spawn + the
  channel bind — milliseconds, but a loaded runner gets the full budget)
  and fails fast on the child's own death (`try_wait` — a startup crash
  does not cost the full budget); every assertion after "ready" runs
  against a server that ANSWERED (its signal handler is registered within
  microseconds of startup — long before any SIGTERM the test can send,
  which follows a full status round-trip). The POSIX stale
  take-over waits out the E7S1 threshold (`stale_after` 1 s) inside the
  ready budget. A Drop guard kills + reaps every child and removes every
  dir — no orphans across a panic (a child a test already reaped is
  marked `exited` — the guard does not re-kill/re-wait the pid, closing
  the pid-reuse window).
- **macOS CI fix** (fix-round-2, run 50125971524 — the rebased head's
  first macOS pass): (a) **socket-path budget** — the E7S1 fix-round-3
  class, in THIS story's e2e helper: the two failing tests' dirs
  (`killed` 27 bytes, `sigterm` 28) put the take's 29-byte temporary
  (`.pi-tmp-<8hex>-server.sock` + the separator) over the macOS
  103-byte `MAX_SOCKET_PATH_BYTES` once the CI runner's TMPDIR (49 —
  pinned by the E7S1 evidence; the failing run's own TMPDIR measures 48,
  the same 105-byte total) is added — the serve child's typed short-path
  guard fired (exit 1; the ready-wait fail-fast panicked). The helper now
  uses the E7S1 shape — 6-hex suffix + short tags (binding dirs ≤ 22 →
  temp ≤ 100, margin ≥ 3; `nobody` — 25 — never binds; the arithmetic is
  recorded at the helper site). The code's typed guard is unchanged — it
  was correct (the symlink short path is E7S6's); the tests comply now.
  (b) **stderr surfacing** — the serve child's stderr was nulled, so the
  typed startup error was invisible (it took a CI-log dig to connect the
  exit-1 to the guard): the e2e now pipes the child's stderr (the E7S3
  reader-thread pattern — a reader thread feeds the lines as they arrive)
  and the ready-wait death panic includes the captured text. Linux is
  unaffected (the 108-byte budget; the capture changes test code only).
- **`--data-dir` on both subcommands**: the test/dev knob the e2e drives
  (a managed run never touches the real home dir); without it, both use
  the canonical data dir (E7S6 — the provisional E7S1 platform dir never
  shipped and was replaced outright; the short-path caveat is gone — the
  E7S6 short link covers deep data dirs).
- **The status payload is an open contract** (D27 — open, assumed until
  decided): the field set is documented in `src/server_cli.rs`'s module
  docs; `start/stop/restart/list/paths` stay E7S5, worker spawning stays
  E7S4 (D28 lean hold), backgrounding/detaching stays E7S3 (D29
  foreground).
- **The store hold reuses the existing code** (D26b): the session store is
  the on-disk JSONL v3 files; `session_count` reads them on demand through
  WP-609's `crate::session::list_roots` (the same source as
  `--list-sessions`/the TUI picker) — NO new store accessor, no new store
  format. A note for later: the count reads every session file per
  `status` answer (fine at daemon scale; a dedicated count accessor is an
  obvious follow-up if a large store ever shows up in `status` latency).
- **Session fixtures are DATA, not code**: the e2e writes one JSONL v3
  header line per session file (the `session_io.rs` shape) as a data
  fixture; the unit suite writes through the real v3 writer
  (`Session::create`). No embedded code anywhere (the AGENTS.md rule).
- **The store-root dedup is daemon-scoped (follow-up carried)**: the
  daemon dedups its OWN store roots (`dedup_store_roots` in
  `src/server_cli.rs` — canonicalize + first-wins, so a `sessionDir`
  overlapping the default `<agent_dir>/sessions` cannot double
  `session_count`; S-12). The shared accessors (`cli::listing_roots` /
  `session::list_roots`) deliberately keep their no-dedup behavior — an
  accessor-level dedup would also fix the duplicate listing in
  `--list-sessions`/the TUI picker (and cover overlaps the daemon's
  construction cannot see, e.g. a custom root enclosing the default), so
  it is a separate follow-up ticket, not a silent E7S2 edit (the PR
  residual carries it to the user).