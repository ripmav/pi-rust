# E7S3 Supervisor (p4 server architecture — the supervisor slice)

Test files: `tests/e7s3_supervisor.rs` (+ the in-crate unit suite in
`src/server_supervisor.rs` `mod tests` — their homes; rows S-06…S-11
cross-reference them)
Issue: E7S3 (`docs/epics.md` — Epic E7, Milestone M18; ADR 0008 D24;
design defaults D29–D30 in `docs/decisions-open.md` — open, assumed until
decided; the p4 reference: `/tmp/pi-upstream-e7/apps/p4/src/supervisor.ts`;
branch `feat/e7s3-supervisor`, PR pending)

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| S-01 | e2e the full lifecycle arc: start → crash → restart → graceful stop | the built binary's `supervise` as a test-managed child (no PTY, cross-platform); the kill gated on the supervisor's OWN served line (`the server serves (pid N)`); the serve child hard-killed by pid after the gate; `status` polled throughout | the serve child comes up (the served line names it; `status` answers with the payload field set, same pid); the process-group shape (POSIX, `ps`-proven): the supervisor leads its group (pgid == its pid — the setsid detach) and the serve child JOINED it; the hard kill → the supervisor restarts (first backoff 1 s — the second served line, a NEW pid, a fresh `status` answer); the graceful stop (POSIX, `kill -TERM` to the SUPERVISOR): it exits clean (0), the serve child's process group is dead (the pid is gone), the channel lock is released (the socket file is gone) and `status` reads "not running" | `e2e_supervise_starts_serve_and_restarts_after_crash` (the POSIX signal/group assertions are `#[cfg(unix)]` — the start/crash/restart arc is cross-platform) |
| S-02 | The start-check refuses a build that will not start   | the data dir is an existing FILE (the E7S1 take cannot work — the serve child exits before serving); the supervisor's stderr captured | the supervisor ENDS with the child's exit code (p4: "the supervisor ends with its exit code" — exit 1), names the refusal ("refusing" on its stderr), and does NOT loop (bounded: still running past the bound = the test fails — a retry loop would take ~31 s, p4's TRIES schedule; the refusal was immediate) | `e2e_start_check_refuses_a_build_that_will_not_start` |
| S-03 | The channel is usable under supervision               | the S-01 supervision running; the library client drives a `ping` round-trip over the E7S1 channel (the exact path the start-check rides) | the `ping` answers (`{"pong": true, "pid": …}` — the serve child's pid from the status payload); the supervisor stops clean (`kill -TERM` + reap) | `e2e_ping_answers_under_supervision` |
| S-04 | The help path is clean                                | `pi-rust supervise --help`                                                                               | exit 0; the usage line + the options (no side effects — no detach, no child)                                                                    | `e2e_supervise_help_is_clean`                      |
| S-05 | The CLI help stays byte-exact                         | `tests/cli_help.rs` (existing) — `pi-rust --help` vs the `docs/cli-reference.md` fence                 | the `supervise` subcommand row is in both, byte for byte (the USAGE + the fence updated in lockstep)                                          | `cli_reference_matches_help_output` (existing)     |
| S-06 | Unit: the backoff schedule                            | `src/server_supervisor.rs` `mod tests` — `Backoff::next` eight times                                    | the story's 1/2/4/8/16 s and then the cap holds (16 s — the documented lean deviation from p4's 30 s cap)                                     | `the_backoff_schedule_is_1_2_4_8_16_and_caps`      |
| S-07 | Unit: the settled-run reset                           | the decision path — served crashes after a SHORT run, then after a SETTLED run (>= 60 s, p4's `SETTLED_MS`) | the first wait doubles (1 s → 2 s); after a settled run the schedule RESETS to 1 s ("no crash in a row" — p4 parity)                          | `the_settled_run_resets_the_crash_backoff`         |
| S-08 | Unit: `RESTART_EXIT` semantics                        | `RESTART_EXIT` = 75 (the p4 value — `files.ts:515`); a served start ending with 75 after a crashed start; an unserved start ending with 75 | the supervisor restarts AT ONCE (`Action::RestartNow`) and the backoff RESETS (the next crash waits 1 s, not 2 s); the ask wins even before a start served (p4 checks it first) | `restart_exit_is_75_per_p4` + `restart_exit_restarts_at_once_and_resets_the_schedule` |
| S-09 | Unit: the start-check decision                        | `Starts::next` over the end shapes: a first start that dies before serving; a clean exit (0) before/after serving; a served start that crashes; restarts that die before serving (the TRIES schedule) | the first start's death ENDS the supervision with the child's code (the refusal — no loop); exit 0 ends clean; a served crash waits on the backoff; post-served pre-serving deaths retry 1/2/4/8/16 s (5 tries — p4's `TRIES`), then give up; a start that serves clears the failed count | `a_first_start_that_dies_before_serving_is_refused` + `failed_restarts_are_tried_five_times_then_given_up` |
| S-10 | Unit: the argument parsing + the child command        | `parse_supervise_args` / `serve_child_args`                                                             | supervise: `--data-dir`/`--agent-dir`/`--session-dir` captured; `--help` → the help sentinel; an unknown argument and a missing value are typed errors; the child command = the same binary's `serve` with the dirs passed through (the supervisor wraps, it does not modify) | `the_argument_parsing_covers_the_surface` + `the_child_command_carries_the_dirs` |
| S-11 | Unit: the process-group helpers (POSIX)               | `getpgid(0)` / `kill(-pgid, 0)` / `kill(pid, 0)` — the raw ABI surface (no `libc` crate)                | the caller belongs to a group; its own group probes (signal 0 — no delivery); a pid that leads no group fails the probe (ESRCH — the `process_alive` reading); the group-leader gate reads consistently with std's pid | `the_process_group_helpers_work` (`#[cfg(unix)]`) |

Notes:

- **The served gate (the determinism crux — why the e2e is not racy):**
  the supervisor's start-check polls the channel every 150 ms; the test's
  own `status` poll runs every 100 ms — the test CAN see the serve child
  before the start-check's next probe does. A kill inside that window
  lands while the start-check is still running: the child's death reads
  as "died before serving" → the FIRST-START REFUSAL (found while
  building this e2e — the crash test failed deterministically without
  the gate). The e2e therefore kills only after the SUPERVISOR's own
  served confirmation (`the server serves (pid N)` — the lean twin of
  p4's "listening"): the order is deterministic on loaded runners, and
  the start-check's served detection is itself part of what the e2e
  proves. The full 1/2/4/8/16 schedule is unit-tested (S-06/S-07/S-09);
  the e2e proves ONE crash → restart cycle (the first backoff is 1 s).
- **Windows runtime verification (the lean equivalent — documented
  deviation):** Windows has no `setsid`/process groups in the std
  surface — the supervisor stays a plain process; console ctrl-c reaches
  BOTH the supervisor and the serve child (the child traps it — the E7S2
  graceful path), so a foreground stop works; a detached Windows stop is
  "kill the supervisor" (the kernel frees the pipe's name at child exit
  — the E7S1 path). Whole-tree kills would need Windows job objects
  (`windows-sys` `Win32_System_JobObjects`) — a FLAGGED follow-up
  (E7S5/E7S6 hardening), not a new dependency here. The crash → restart
  arc (S-01's cross-platform part) is the Windows story surface; the
  signal/group assertions are `#[cfg(unix)]`. CI's Windows runner is the
  first runtime pass (the same posture E7S1/E7S2 recorded).
- **Detachment (POSIX):** `setsid(2)` at startup (a new session +
  process group, the supervisor as leader; the serve child joins — the
  p4 shape "it leads a process group its server joins"). EPERM (already
  a group leader — an interactive shell with job control) is fine: the
  group is led either way. A group that could NOT be established (exotic
  `setsid` failures) is detected up front (`getpgid(0) == getpid()`) and
  the shutdown degrades to signalling the child pid — never a group that
  might contain foreign processes. Stdlib-first: the three POSIX calls
  are raw ABI declarations (`extern "C"`, no `libc`/`nix` crate); the
  signal numbers (SIGTERM 15, SIGKILL 9) and ESRCH are identical across
  the Linux/macOS/BSD targets this builds for.
- **Shutdown:** SIGINT/SIGTERM (POSIX) / console ctrl-c (Windows) → the
  flag is set BEFORE any kill (p4's order — a stop's child death must
  never read as a crash); SIGTERM to the child's process group (the
  group includes the supervisor itself — harmless: the live tokio
  handler catches the self-directed signal, kept registered until the
  process ends); a 5 s grace, then SIGKILL to the CHILD PID only (SIGKILL
  to the group would kill the supervisor before it can reap and report);
  exit 0. `serve`'s graceful path releases the lock; a hard-killed
  child's stale socket file is cleaned by the next take (the E7S1 path —
  the backstop).
- **The guard kills the GROUP (POSIX):** a hard-killed supervisor must
  not orphan its serve child (the child outlives it and holds the data
  dir) — the e2e's Drop guard runs `kill -KILL -<pgid>` while the
  supervisor is alive (the pid-reuse-safe order: the zombie keeps the
  pgid reserved), then the supervisor alone, then removes the dirs (the
  E7S2 guard pattern).
- **`RESTART_EXIT` has no producer yet (documented lean deviation):**
  75 per p4 (`files.ts:515`), mapped to an at-once restart with a
  schedule reset (S-08) — but nothing in E7S2's `serve` emits it (the
  restart command surface is E7S5); the mapping activates when a
  producer lands, without a supervisor change (the supervisor WRAPS
  `serve`; it does not modify it).
- **Logging (lean deviation):** p4 writes `logs/server.log` + a
  `start.json` failure record; the lean equivalent prints supervisor
  lines to stderr (the lifecycle: `the server starts (pid N)`, `the
  server serves (pid N)`, the restart/refusal reasons — the p4 `exit N`
  / `signal S` wording included) and lets `serve`'s own corelog stand.
  The log-file layout + the start-failure state file are follow-ups
  (E7S5/E7S6).
- **Data dir (PROVISIONAL until E7S6):** `--data-dir` or the E7S1
  provisional platform dir; the start-check probes that dir's
  `server.sock`; the SHORT temp dirs (the E7S1 socket-path rule) the e2e
  drives.
- **No new dependencies** (the repo rule): std + the existing tokio
  (`signal` feature — the E7S2 daemon already uses it) + the three raw
  ABI declarations above; the E7S1 channel + the E7S2 daemon are reused
  untouched (the supervisor wraps — no `server_cli.rs`/`server/` edit).
- **Session fixtures are DATA, not code:** the e2e writes no session
  files (the supervisor story needs none — the daemon's store is the
  E7S2 fixture pattern's); no embedded code anywhere (the AGENTS.md
  rule).
- **Out of this story (per the epic):** the control CLI
  `start/stop/restart/list/paths` (E7S5 — `supervise` is the spawnable
  mechanism, not the product surface), session/worker spawning + IPC
  (E7S4), the file-layout rework (E7S6), the session-store bridge
  (E7S7), the Windows job-object group kill, and any change to
  `serve`/`status` (E7S2 — settled).