# E7S5 Server-control CLI (p4 server architecture — the control surface)

Test files: `tests/e7s5_control_cli.rs` (+ the in-crate unit suites in
`src/server_control.rs` and `src/server_supervisor.rs` `mod tests` —
their homes; rows C-07…C-09 cross-reference them)
Issue: E7S5 (`docs/epics.md` — Epic E7, Milestone M18; ADR 0008 D24;
design decisions D-1…D-8 in the WP brief — made; the p4 reference:
`/tmp/pi-upstream-e7/apps/p4`; branch `feat/e7s5-server-control-cli`, PR pending)

**E7S6 update:** the `paths`/`status` reporters this story added now
report the CANONICAL layout (E7S6 — the four file kinds + the pid-file
location; the provisional E7S1 resolution they carried never shipped and
was replaced outright). The matrix rows below record the E7S5-era field
sets ("the provisional resolution as-is" in C-01/C-09 reads as "the
resolved layout as of E7S5"); the current contract is
`src/server_cli.rs`'s module docs + E7S6's
[`e7s6-file-layout.md`](./e7s6-file-layout.md). The control-CLI surface
(`start`/`stop`/`restart`/`list`/`paths` + the pid-file/stop-request
contracts) is UNCHANGED — only what `paths`/`status` report moved.

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| C-01 | e2e the full control arc (A1–A4)                      | the built binary's `start` in fresh dirs with 3 session fixtures (DATA, the e7s2 pattern); every `pi-rust` call captures stdout AND stderr via temp files + a bounded wait (the `start`-spawns-`supervise` shape — see the notes: a stdout PIPE never reaches EOF on Windows — the handle-inheritance leak, the bug-5 fix) | cold `start` exits 0 (the confirmation names the serve pid; `<data-dir>/supervisor.pid` names the supervisor, alive); `status` answers (the payload's pid = the confirmation's, `session_count` 3); `list` answers (human table + `--json` — the `--list-sessions` field set, D-5); `paths` answers (human rows + `--json` — data/agent/settings/mcp/auth/store/socket, the provisional resolution as-is); the second `start` exits 1 ("already runs"); `restart` exits 0 with a NEW serve pid (the store survives, `list` still answers); `stop` exits 0 — the supervisor AND the serve child are gone (bounded pid-liveness), the pid file is gone, POSIX: the socket file is gone, the channel reads "nobody", the lock is re-takeable (the library take); `stop` again exits 1 ("not running"); `status`/`list`/`paths` with no server exit 1 each; `restart` from cold = start (a NEW pid, serving) | `e2e_control_lifecycle_start_status_list_paths_restart_stop` |
| C-02 | e2e the pid-file contract (A1's crash-loop case + the stale cleanup) | the test writes its OWN live pid into `<data-dir>/supervisor.pid` (no server exists — the deterministic crash-loop shape: pid live, socket silent); then a DEAD recorded pid (a spawned + reaped child's pid) | the live pid file REFUSES `start` (exit 1, "already runs" + "supervisor pid"; nothing else changes — no socket, the pid file untouched); the dead recorded pid is REPLACED — `start` proceeds (exit 0, the pid file ends up naming the new alive supervisor); the test's `stop` exits 0 | `e2e_start_refuses_when_pid_file_live_and_socket_silent` |
| C-03 | e2e the stop-request-file mechanism (the Windows stop — the poller runs on EVERY platform) | `supervise` spawned directly (the e7s3 harness shape); the stop-request file written (what `stop` writes on Windows — the poller consumes it everywhere); the supervisor's exit bounded | the supervisor exits CLEAN (0); the pid file is gone (the own-pid removal); the stop request is CONSUMED (the poller removes it); the serve child is gone (bounded); the channel reads "nobody"; the lock is re-takeable | `e2e_stop_request_file_stops_the_supervisor_gracefully` |
| C-04 | the documented limit: an UNSUPERVISED server          | a foreground `serve` (the e7s2 fixture pattern — no supervisor, no pid file), ready over the channel | `stop` exits 1 ("not started under supervision"); `restart` aborts with the stop's reason (exit 1 — starting would refuse anyway); the foreground server keeps serving (the refusal did not disturb it) | `e2e_stop_refuses_an_unsupervised_server` |
| C-05 | the help paths are clean                              | `pi-rust start/stop/restart/list/paths --help`                                                        | exit 0 each; the usage line + `--data-dir` (no side effects — no spawn, the E7S2/E7S3 subcommands' shape)                                   | `e2e_control_help_is_clean`                        |
| C-06 | The CLI help stays byte-exact                         | `tests/cli_help.rs` (existing) — `pi-rust --help` vs the `docs/cli-reference.md` fence                 | the five new subcommand rows are in both, byte for byte (the USAGE + the fence updated in lockstep — the "diff-tested CLI doc")              | `cli_reference_matches_help_output` (existing)     |
| C-07 | Unit: the argument parsing + the child command + the formatters | `parse_dirs_args`/`parse_stop_args`/`parse_query_args`/`supervise_args`/`format_list_human`/`format_paths_human`/`StopOutcome::message` | the dir flags (start/restart), `--data-dir` (stop), `--data-dir`+`--json` (list/paths) captured; `--help` → the help sentinel; unknown args + missing values are typed errors; the supervise child command = the same binary's `supervise` with the dirs (the data dir ALWAYS explicit); the list table = the count header + aligned rows (the null cells render `-`, the file path stays in `--json`); the paths rows = the aligned labels; the outcome messages name the case | `the_argument_parsing_covers_the_surface` + `the_supervise_child_command_carries_the_dirs` + `the_list_human_format_is_a_table_over_the_contract_fields` + `the_paths_human_format_is_aligned_rows` + `the_stop_outcome_messages_name_the_case` |
| C-08 | Unit: the pid-file contract + the POSIX stop          | `claim_supervisor_pid_file`/`remove_supervisor_pid_file`/`read_supervisor_pid`/`request_stop` over a temp dir (+ a spawned sleeper for the signal) | claim (create_new) records our pid; a LIVE recorded pid → `LiveOther` (the refusal); a DEAD/unparseable one is REPLACED (the stale-pid cleanup); the removal own-guard (a foreign pid file is not ours to remove, our own goes); `request_stop`'s SIGTERM ends a spawned sleeper (a signal death, not clean) | `the_pid_file_claim_replaces_a_stale_pid_and_refuses_a_live_one` + `request_stop_signals_the_recorded_pid` (`#[cfg(unix)]`) |
| C-09 | Unit: the `list`/`paths` channel handlers             | the daemon's `handle()` over a hold with 2 real session files (the E7S2 fixture pattern)               | `list` answers the JSON array (the `--list-sessions` field set — file/id/cwd/name/parentSession/updated/entries); the count matches `status`'s `session_count` (one listing source); `paths` answers the resolved set (data/agent dirs, settings/mcp/auth paths, store roots, the socket path — the provisional dirs as-is); the unknown command still names the set | `the_list_and_paths_handlers_answer_the_control_surface` + `the_status_payload_has_the_documented_field_set` (existing — the `restart`-is-unknown assertion holds: `stop` is NOT a channel command, D-2) |
| C-10 | e7s3 regression update (the E7S5 behavior change)     | `tests/e7s3_supervisor.rs` S-12 (the second supervisor) + S-02 (the broken data dir)                    | S-12: the refusal now lands EARLIER (the E7S5 pid-file claim refuses BEFORE any spawn — "already runs" replaces the "did not come up" assertion; the pid-match logic stays pinned by the unit test); S-02: the supervisor's OWN pid phase refuses the data dir that cannot work (the exit code + the "refusing" wording + the bound unchanged) | `e2e_a_second_supervisor_on_the_same_data_dir_is_refused_not_looping` + `e2e_start_check_refuses_a_build_that_will_not_start` (e7s3 suite) |
| C-11 | e2e a REFUSED second supervisor keeps a pending stop request (the review Q1 ordering) | the pid file names a LIVE stand-in (the test's own pid — the trust is the OS user, the 0700 dir) with a `stop.request` beside it; a second `supervise` spawned directly (stderr null; the refusal spawns nothing) | the second supervisor REFUSES at the pid claim (exit 1); the pending `stop.request` SURVIVES the refusal (pre-fix the startup cleanup ran BEFORE the claim — the refusal deleted the live first supervisor's stop ask; post-fix the removal lands after a successful claim); the stand-in pid file untouched | `e2e_a_refused_second_supervisor_keeps_a_pending_stop_request` |
| C-12 | Unit: the pre-serving death clears the child record (bug-round-1 finding 1) | `SupervisorState`: the spawn records a child pid; the `Died` arm + the served path clear it through the SAME named root | after the clear the pid reads as ABSENT — the Windows terminate + the POSIX escalation find no child across a retry gap (pre-fix a child that died BEFORE serving kept its pid recorded through the `Action::Wait` gaps — a stop landing there could open/signal a dead, possibly REUSED pid); the clear is idempotent | `a_child_that_died_before_serving_is_not_named_by_the_stop_paths` |
| C-13 | Unit: the out-of-range recorded pid (bug-round-1 finding 2) | `read_supervisor_pid` over `0`, `2^31`, `u32::MAX`, a normal pid | `0` (POSIX `kill(0, …)` signals the CALLER's process group) and any pid ≥ 2^31 (`as c_int` wraps negative → group/broadcast signal) read as UNPARSEABLE — the stale-cleanup path owns them (the claim REPLACES the file; pre-fix `0` read as a LIVE recorded pid — `kill(0, 0)` probes the caller's own group → a refusal no start could recover from); a normal pid reads | `an_out_of_range_recorded_pid_reads_as_unparseable` |

Notes:

- **The Windows stop mechanism (the open implementation question —
  decided: option (a), the stop-request file):** a detached Windows
  supervisor's console is not reliably reachable from another process
  (the E7S3 module doc's finding), and E7S3's watcher only accepts
  console ctrl-c — so `stop` writes `<data-dir>/stop.request`, which a
  poller thread (every 250 ms — the worker sweeper's cycle) consumes:
  the stopping flag is set (the idempotent graceful-shutdown path) and,
  on Windows, the recorded serve child is terminated by pid
  (`OpenProcess(PROCESS_TERMINATE)` + `TerminateProcess` — a detached
  Windows child has no console to ctrl-c; TerminateProcess is the
  kernel-frees-the-pipe-name release, the E7S1 path). The mechanism
  works while the serve child CRASH-LOOPS (the poller is independent of
  the child's state — the backoff sleep / the start-check both cut short
  on the stopping flag) — the scope's hard constraint. The poller runs
  on EVERY platform (the POSIX path is the safety net + the
  cross-platform e2e coverage: C-03 proves the mechanism's core on
  linux/macos CI; the Windows CI runner exercises the `stop` command's
  own file-write branch; the unix path keeps SIGTERM — the E7S3 signal
  path, unchanged). The ctrl-c path does NOT terminate the child (the
  console reaches it there — the E7S3 behaviour stays). The Windows
  child termination's pid-reuse window is bounded by the record's
  clearing: the loop clears the child record the moment it reaps a
  child — `Died` BEFORE the retry waits, served after the wait (the
  bug-round-1 finding 1 fix: pre-fix a pre-serving death kept the
  record through the retry gaps — up to ~31 s across the schedule —
  and a stop landing there could open/signal a dead, possibly REUSED
  pid) — so the residual window is the instant between a child's death
  and the loop's clearing (the loop reaps promptly — microseconds
  wide), the same documented class as the POSIX escalation's; Windows
  does not recycle a pid immediately. The `stop` command's bounded wait
  (30 s) then requires the supervisor GONE and the channel RELEASED
  (`ping` → nobody) — the A2 observables.
- **The Windows code is type-checked in isolation:** the repo's
  `x86_64-pc-windows-msvc` cross-check is blocked on this host by
  `aws-lc-sys`'s C build (no MSVC C toolchain for the target — an
  environment limit, not a code one), so the three windows-sys call
  sites (`OpenProcess`/`GetExitCodeProcess`/`TerminateProcess` +
  `CloseHandle`) were verified in an isolated scratch crate against
  windows-sys 0.101 (the channel's existing dependency — NO new crate,
  NO new feature, D-8: `Win32_System_Threading` + `Win32_Foundation`
  are already declared). The isolated check CAUGHT a real bug first
  (`windows_sys::core::BOOL` is `i32` in 0.101 — the inherit flag is
  `0`, not `false`). The windows-latest CI runner is the first RUNTIME
  pass (the same posture E7S1/E7S3 recorded).
- **The pid-file contract (the E7S3 module's — `server_supervisor.rs`):**
  `supervise` claims `<data-dir>/supervisor.pid` at startup (create_new;
  a recorded pid that is no longer alive — or content that will not
  parse — is replaced, the stale-pid cleanup; a LIVE recorded pid is a
  refusal: exit 1, "another supervisor already runs … refusing to start
  a second one" — two supervisors never coexist; the pid file's lean
  stand-in for p4's `supervisor.sock`, D-3 forbids the second socket —
  and it discharges the E7S3 doc's "handed to E7S5" residual: the
  startup refusal + the stop-discovery handle). The file is removed on
  EVERY exit path (the own-pid guard — the channel take guard's token
  pattern's pid twin); a hard kill's leftover is the stale-pid
  cleanup's input. The file lives in the private (0700) data dir — the
  trust is the OS user (the E7S1 model, no token). `stop` NEVER removes
  the pid file (the supervisor's removal + the stale cleanup own that —
  `stop` stays a reader; a stale file never blocks the next `start`:
  C-02 proves it).
- **The pid-reuse limit (documented, not solved):** a recorded pid
  reused by an unrelated process reads as live — `start`'s refusal /
  `stop`'s signal would then target a process that is not the
  supervisor: if the reused process SURVIVES the ask, the bounded wait
  ends with the timeout message; if it dies from it (or was already
  gone), the wait reads the dead pid + the released channel and `stop`
  reports success having stopped nothing (the review Q4 — the old
  "ends with the timeout message" claim was accurate only for the
  surviving case). The window needs the OS to
  recycle the exact pid while the data dir still holds its file — the
  E7S1 trust model's threat actor is the 0700 dir's owner, and a
  process-identity check (start time / token) is the E7S6 hardening's
  shape if ever needed.
- **The stdio decision (why `start` inherits, never pipes):** `start`
  spawns `supervise` with stdin/stdout null and stderr INHERITED. The
  supervised chain must OUTLIVE its spawner: a stderr pipe owned by
  `start` would close at `start`'s exit, and every later lifecycle
  write (`say`'s `eprintln!`, the serve child's corelog) would fail —
  `eprintln!` PANICS on a write error — taking the server down (the
  restart path would then read as a crash loop). The inherited stderr
  is the user's terminal (the lifecycle lines stay visible — the lean
  log's E7S3 posture) or a file (the p4 log-file layout stays an E7S6
  follow-up). The inherited stderr still dies with its TERMINAL (the
  bug-review r1 finding 3): POSIX `setsid` shields the chain from
  SIGHUP, but once the spawning tty is gone the inherited fd fails
  writes with EIO — an idle server survives (nothing writes), the next
  lifecycle/log write panics and takes the chain down (a graceful
  `stop` still succeeds — its file ops never touch stderr). Redirect
  stderr to a file until E7S6's log layout. The e2e captures the CLI's
  stdout AND stderr through temp FILES for the same reason (a pipe
  would block the capture's EOF on the success path — the file has no
  EOF semantics — and on Windows a stdout pipe NEVER reaches EOF when
  the CLI spawns the long-lived chain: CreateProcess hands every
  inheritable handle to the child, so the pipe's write end survives
  inside `supervise`/`serve` after `start` exits — the bug-5 hang);
  the refusal tests additionally assert the supervisor's own lines
  from the stderr file.
- **The refusal order (`start`):** the pid file live (covers the
  crash-looping child — pid live, socket silent → still refuses, C-02)
  is checked FIRST, then the channel answering (`ping`) — the scope's
  "pid file live OR the channel answers" (D-2). Both exit 1 with the
  "already runs" message (the serve path's shape). The serving poll
  (`ping`, 150 ms cycle, one probe's 2 s deadline — the supervisor's
  start-check knobs) treats a pid-less or failed answer as NOT the
  confirmation (a foreign/older server — the E7S3 start-check's
  identity rule's lean twin); the 90 s ceiling is the safety net (the
  supervisor resolves within ~35 s on the COMMON paths — it refuses a
  silent start at 30 s, retries failed starts on the TRIES schedule,
  or serves; the review Q5: an exotic child alive near the start-check
  timeout on EVERY retry can exceed the ceiling — 6 × 30 s checks +
  31 s of waits ≈ 211 s; the deadline message is then the safety net,
  and it is safe + actionable: the supervisor keeps running,
  `pi-rust stop` reaches it). The supervise process dying before serving surfaces its
  exit code + the reason (the start-check refusal — its own lines went
  to the inherited stderr).
- **Exit codes (D-7):** 0 clean · 1 fatal/not-running/refused (the repo
  convention — `server_cli.rs`). The `stop` outcomes: stopped (0) /
  not-running (1, "no live supervisor pid file and no server answers")
  / unsupervised (1, "not started under supervision (or its supervisor
  died)") / failed (1, the reason — the bounded wait timed out). The
  queries with no server: 1 ("server not running" — the `status`
  client's shape). `restart` = stop-then-start; a stop that FAILS (or
  an unsupervised server) aborts with the stop's reason (starting would
  refuse anyway); sequential, single-user (documented — no
  concurrent-restart race to solve; the pid file refuses the duplicate
  the same way `start` does).
- **`list`/`paths` (the D27 set's growth — D-4: no other new commands;
  `stop` is NOT a channel command):** `list` = a JSON array of the
  `--list-sessions` NDJSON row's field set (file/id/cwd/name/
  parentSession/updated/entries — D-5, the existing
  `crate::session::list_roots` listing, most recently modified first,
  read on demand through the SAME source that backs `status`'s
  `session_count`); human = the count header + aligned rows (the
  `file` path stays in `--json` — a full path would bury the table).
  `paths` = the resolved paths AS THE DAEMON RESOLVES THEM — the
  canonical E7S6 layout (the four file kinds + the pid-file location;
  the PROVISIONAL E7S1 dirs this story shipped were replaced by E7S6):
  data dir, agent dir, `settings.json`/`mcp.json`/
  `auth.json` under the agent dir (the config-path components that
  exist), the store roots, the socket path (the channel's logical path
  — on Windows the pipe name's hash input, the E7S1 posture); human =
  aligned rows like `format_status_human` (D-5). `--json` = the payload
  as one JSON line (the `status` pattern). The server_cli.rs module doc
  carries the payload field-set contract (the D27 note grows).
- **The e7s3 behavior change (C-10 — honest bookkeeping):** the
  second-supervisor refusal now lands at the pid-file claim (BEFORE any
  spawn — S-12's "did not come up" assertion becomes "already runs";
  the pid-match hardening's regression stays pinned by the unit test
  `a_ping_answer_counts_as_served_only_when_it_echoes_the_child_pid`),
  and the broken-data-dir refusal now lands at the supervisor's OWN
  `ensure_data_dir` (before any spawn — S-02's exit code + the
  "refusing" wording + the bound are unchanged). Both e7s3 rows +
  notes are updated in the same PR (the E7S3 test doc's S-02/S-12
  rows).
- **Determinism on loaded CI runners:** every wait polls with a
  generous budget (30 s ready / 10 s gone / 120 s per invocation / the
  stop command's own 30 s bound); no long sleeps — and every wait is
  BOUNDED with a failure message naming the phase (the bug-5 fixes:
  run 51359294143's windows-latest job burned 31 min in an unbounded
  `wait_with_output` on a `start` call — the per-invocation bound fails
  the test in ~2 min naming the invocation, and the per-phase
  `eprintln!` markers — cargo prints a failed test's captured output —
  say exactly which phase hung). The temp dirs are SHORT (the E7S1 socket-path
  budget — `pi-e7s5-e2e-<tag>-<6hex>` ≤ 25 for the binding tags; the
  e7s3 macOS-budget note's rule). The session fixtures are DATA (JSONL
  header lines), never embedded code (the AGENTS.md rule). The Drop-less
  explicit tails (the tests own their dirs) + the e7s2/e7s3 guard
  patterns cover the failure paths.
- **No new dependencies (D-8):** std + the existing channel surface
  (`exchange`/`socket_path`/`ServerChannel`); the Windows pid/child
  calls ride the channel's existing windows-sys dependency (features
  already declared). The `supervise` child is the current exe (no new
  binary — D-1; the branding note stays open per the WP).
- **Out of this story (per the epic):** the E7S6 layout rework (landed
  since — `paths` reports the canonical layout), the p4 log-file layout
  (`logs/server.log` + `start.json` — the inherited stderr stands), the
  process-identity check for the pid-reuse window, `supervisor.sock`
  (D-3), the Things-Layer/web/plugins (ADR 0008 out-of-scope list), and
  any change to `serve`/`status` beyond the additive `list`/`paths`
  handlers (E7S2 — settled; the daemon wraps, it does not change).
