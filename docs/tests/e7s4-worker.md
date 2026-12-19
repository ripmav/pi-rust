# E7S4 Worker per session (p4 server architecture — the worker slice)

Test files: `tests/e7s4_worker.rs` (+ the in-crate unit suites in
`src/server/worker.rs` `mod tests` — the registry/protocol/lock — and
`src/worker.rs` `mod tests` — the entry's parsing; their homes; rows
W-09…W-23 cross-reference them)
Issue: E7S4 (`docs/epics.md` — Epic E7, Milestone M18; ADR 0008 D24/D26a;
design defaults D31–D34 — D31/D32 in `docs/decisions-open.md` open,
assumed (a)/(a) until decided, D33/D34 defaults; the p4 reference:
`/tmp/pi-upstream-e7/apps/p4/src/worker.ts`, `src/current-workers.ts`,
`plugins/runner/worker-process.ts`, `src/server.ts` (`IDLE_MS`);
branch `feat/e7s4-worker`, PR pending)

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| W-01 | e2e two sessions = two workers                        | `serve` in fresh dirs (test-managed child, no PTY); `worker.spawn` for `s1` + `s2` over the channel; the workers' lifecycle driven by the sweeper/heartbeats | two worker PROCESSES (distinct pids — D26a), distinct ascending incarnations; both reach `running` (hello over the channel); the workers' session files count in `status` (`session_count` — the store is the worker's, D26b); a second `worker.spawn` for a RUNNING session is refused naming the live worker (p4: one worker at a time); the server answers `ping` throughout | `e2e_two_sessions_two_workers` |
| W-02 | e2e THE CRASH BOUNDARY (D34 — the story's crux)       | two workers running (stall window 3 s, heartbeats 300 ms); worker A HARD-KILLED by pid (cross-platform: POSIX `kill`, Windows `taskkill /F` — the E7S3 lesson) | the server detects A's death and CLEANUPS its record (the `workers` list drops A; the corelog "crashed — cleaned up; the server keeps serving" line on serve's stderr); worker B KEEPS RUNNING — the same pid, `running`, past 5 s (> the 3 s stall window — its heartbeats are the liveness the sweeper sees); THE SERVER SURVIVES (`ping`/`status` answer, the serve child alive); A's session file survives the crash (the store is on disk, D26b) | `e2e_a_crashed_worker_is_cleaned_up_the_other_keeps_running` |
| W-03 | e2e the crashed session's worker respawns             | W-02's kill + cleanup, then `worker.spawn` for the SAME session                                        | the respawn is a NEW process (new pid) with a HIGHER incarnation, reaching `running` inside the budget — proving the record cleanup AND the processLock release (the kernel-held lock released at the crash; a stale file lock would make the respawn wait out the lock and miss the budget); the server healthy through the cycle | `e2e_the_crashed_sessions_worker_respawns` |
| W-04 | e2e idle-stop (D33)                                   | `serve` with `PI_RUST_WORKER_IDLE_MS=1500` (heartbeats 300 ms); one worker spawned, no session activity | the worker idles out — the server arms the stop (sweeper or the heartbeat itself), the worker's bounded close runs (p4's `FORCED_EXIT` 3 s), it says `worker.stop`, the record is removed; the "idle" corelog line lands; the server keeps serving AND the session takes a fresh worker afterwards (the idle stop is a stop, not a failure) | `e2e_idle_workers_are_stopped_by_the_server` |
| W-05 | e2e heartbeat liveness (D33's other half)             | `serve` with `PI_RUST_WORKER_STALL_MS=2000` (heartbeats 300 ms); one worker spawned; 6 s pass (3× the stall window) | the heartbeating worker is NOT declared stalled — the same pid, `running` (stall detection is the heartbeat-LOSS detector — p4's 30 s worker-stall number); the server healthy | `e2e_heartbeats_keep_a_worker_past_the_stall_window` |
| W-06 | e2e the hidden mode (D31)                             | `pi-rust --help` and `pi-rust __worker --help`                                                         | the main `--help` does NOT name `__worker` (internal — the user-facing control CLI is E7S5); the mode's own help names it and says "not user-facing"; both exit 0 | `e2e_the_worker_mode_is_hidden_from_help` |
| W-07 | e2e the worker entry's typed refusals                 | `pi-rust __worker` (no args) and `pi-rust __worker --session ../escape --data-dir …`                    | exit 1 with a naming message: the missing `--session` flag; the session-id trust boundary ("no valid session id" — a path segment, never `.`/`..`; the lock file's name) | `e2e_the_worker_entry_rejects_bad_arguments` |
| W-08 | e2e the processLock (p4 parity)                       | a server-spawned worker for `dup` running; a SECOND `__worker` of the same session spawned manually (`--lock-wait 2`, piped stderr) | the second worker waits out the lock and FAILS naming it ("the session's previous worker still holds the session's lock — it has not exited" — p4's shape); it never touches the store or the channel (the lock is taken FIRST, p4's order); the first worker is UNTOUCHED (still tracked; the server healthy) | `e2e_a_second_worker_waits_out_the_process_lock` |
| W-09 | Unit: the session-id rule (the trust boundary)        | `src/server/worker.rs` — `valid_session_id` over p4's `SESSION_ID` regex cases                          | `^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$` accepted/rejected (uuids, short names, 128 max; `..`, `/`, `\`, spaces, leading `-`/`_`, 129 refused) | `the_session_id_rule_matches_the_p4_regex` |
| W-10 | Unit: the lock path shape                             | `worker_lock_path`                                                                                     | `<data-dir>/workers/<session>.lock` (the p4 `processLock` analogue's home)                                                                  | `the_lock_path_is_under_the_workers_dir` |
| W-11 | Unit: the timing knobs                                | `duration_ms_env` over the shapes; `WorkerKnobs::default`; `FORCED_EXIT`                                | a value parses as ms (zero allowed — an immediate knob); missing/blank/non-numeric/negative take the default (a typo never bricks the daemon); the defaults are the p4 numbers (stall 30 s, idle 5 min, server-silence 5 min, `FORCED_EXIT` 3 s) | `the_knob_parsing_takes_values_and_falls_back` |
| W-12 | Unit: hello/heartbeat pid discipline                  | the registry state machine (childless entries)                                                         | a wrong pid is refused (the stale-worker rule — "a stale worker … exit"); the right pid promotes Starting→Running and returns the incarnation; heartbeats answer no-stop while fresh; an unknown session is a typed error | `hello_and_heartbeat_match_the_pid_and_promote_starting` |
| W-13 | Unit: the stop directive rides the heartbeat answer   | an entry with `stop_requested` armed                                                                    | the heartbeat answer carries `{stop: true, reason}` (the lean server→worker channel — the E7S1 channel is request/response with the server answering; D32's documented deviation) | `a_stop_directive_rides_the_heartbeat_answer` |
| W-14 | Unit: the idle worker is told at its heartbeat        | a Running entry with old ACTIVITY (fresh heartbeat), idle knob 10 ms                                    | the heartbeat itself arms the stop (no sweeper-cycle delay on the directive); the next heartbeat keeps saying stop; fresh activity resets the idle clock (heartbeats are LIVENESS, never activity — p4's idle is "no active session run") | `an_idle_worker_is_told_at_its_heartbeat` |
| W-15 | Unit: the sweeper (reap/stall/idle/cleanup)           | childless entries aged past the stall/idle knobs; terminal records                                      | a stalled worker (no heartbeat past the stall) is failed + the record REMOVED (D34 cleanup); an idle Running worker gets the stop directive armed; Stopped/Failed records with no live child are removed; an armed-stop record stays (the worker still closes) | `the_sweeper_finalizes_exits_stalls_and_removes_terminals` |
| W-16 | Unit: the spawn refusal rule                          | `spawn_refusal` over the statuses                                                                       | every live status (Starting/Running/Stopping) refuses a second spawn (p4: one worker at a time); terminal records (Stopped/Failed) and absent sessions are replaceable | `the_spawn_refusal_rule_is_one_worker_per_session` |
| W-17 | Unit: the status payload's worker view                | two entries (one Starting, one Running)                                                                 | the `workers` array lists both with `{session, pid, incarnation, status}`, sorted by session (a stable payload); `worker_count` matches | `the_status_payload_lists_the_live_workers` |
| W-18 | Unit: the processLock is exclusive (POSIX)            | `WorkerLock::acquire` twice on one session (two fds, same process)                                      | the first takes (the lock file exists under `workers/`); the second waits out its short bound and fails naming the lock (p4's "previous worker" shape); drop releases → the next acquire takes at once; an invalid session id never reaches the path | `the_worker_lock_is_exclusive_and_released_by_drop` (`#[cfg(unix)]` — the Windows `CreateFileW` twin rides CI) |
| W-19 | Unit: the kernel holds the lock, not the file         | acquire → drop → acquire again (the lock FILE remains on disk)                                          | the second acquire takes AT ONCE — the kernel released the dead holder's lock (flock/CreateFileW: released at ANY process exit, even SIGKILL — no stale-file problem, no pid-liveness check; the file is diagnostics only) | `a_stale_lock_of_a_dead_holder_is_taken_over_by_the_kernel` (`#[cfg(unix)]`) |
| W-20 | Unit: the entry's argument parsing                    | `parse_worker_args` over the flag surface                                                               | `--help`/`-h` → the help sentinel; `--session`/`--data-dir` required; `--agent-dir`/`--session-file`/`--lock-wait` captured (the 30 s default lock wait); a missing value / unknown argument are typed errors | `the_argument_parsing_covers_the_surface` |
| W-21 | Unit: the entry's typed refusals                      | the bad shapes (missing flags, `../escape`, non-numeric lock wait)                                      | each is a typed error naming its cause (the trust boundary included — before any path use)                                                  | `the_argument_parsing_rejects_bad_shapes` |
| W-22 | Unit: the session file's default                      | `session_file_path`                                                                                     | the default `<agent-dir>/sessions/<session>.jsonl` (the store's default root — the worker's sessions count in `status`); the explicit file wins | `the_session_file_defaults_to_the_store_root` |
| W-23 | Unit: the help's shape                                | `WORKER_HELP`                                                                                           | names the mode, says "not user-facing", documents the env knobs + the exit codes                                                            | `the_help_names_the_mode_and_the_knobs` |
| W-24 | Unit: the handler's worker surface (extended)         | `src/server_cli.rs` `mod tests` — `handle` with the registry                                            | the `status` payload carries the additive `workers`/`worker_count` fields (an idle server: `[]`/0); every worker-control command without its required params is a TYPED error (no panics on a malformed request); `worker.spawn` with an invalid session id is refused (the trust boundary); the pre-existing assertions (ping/status/unknown-command) are unchanged | `the_status_payload_has_the_documented_field_set` (existing, extended) |
| W-25 | e2e a late answer resyncs the worker (fix-round-1 #1)  | the REAL `__worker` under a CONTROLLED server (a test-owned `ServerChannel` — the handler is the test's; the worker is a CHILD OF THE TEST, its exit code the observable); the first heartbeat's answer delayed past the worker's deadline (the desync trigger); the stop directive armed at heartbeat 3 | the worker drops the channel, reconnects, re-`worker.hello`s (a fresh buffer kills the one-answer-behind desync) — it STILL receives the stop directive and closes clean (exit 0); the resync is in its log; pre-fix the stale answer failed every later id check (`echoes id … protocol mismatch`, forever) and the worker wedged — the test's bound failed it | `e2e_a_late_answer_resyncs_the_worker_and_it_still_stops` |
| W-26 | e2e a refused re-hello is the stale-worker exit (fix-round-1 #2) | the late answer (the connection-level failure) + the server's NEXT hello REFUSED (the restart shape — no record of the worker) | the worker exits NON-ZERO (1) via the designed stale-worker route, naming the refusal; pre-fix the dead connection looped forever — an immortal orphan holding the session's lock while a fresh server knew nothing of it | `e2e_a_refused_rehello_is_the_stale_worker_exit` |
| W-27 | e2e the server-silence close is reachable (fix-round-1 #3) | a server that lives but answers NOTHING past hello #1 (the probe's ping lands as `TimedOut` = "alive"; heartbeat + re-hello time out); `PI_RUST_WORKER_SERVER_SILENCE_MS=1500` | the worker's server-silence close fires (exit 0, the close settling — "the server stayed silent" names it); pre-fix the clock reset on EVERY failure, `silent` was always 0 and the close was dead code (the worker looped forever) | `e2e_a_silent_server_trips_the_server_silence_close` |
| W-28 | Unit: the replacement reap — the helper (fix-round-1 #4) | `kill_and_reap` on a REAL live child (`sleep 60`) | the child is KILLED (a signal death — not a clean exit) + REAPED within the grace (the `Some` status IS the waitpid reap); the no-zombie proof (signal-0 finds nothing) is W-29 | `the_replaced_terminal_records_child_is_killed_and_reaped` (`#[cfg(unix)]`) |
| W-29 | Unit: the spawn replacement leaves no zombie (fix-round-1 #4 — the spawn path) | the REAL `spawn` with a fake "worker" exe: a terminal record whose child is STILL LIVE (the finding's window — the worker's bounded close still running) → a replacement spawn | the replacement succeeds (a NEW pid) and the old worker is GONE + REAPED (signal-0 finds no pid — a zombie keeps answering it forever, the defect's trace); the kernel releases the old worker's flock at the kill (the replacement takes the lock at once); the registry Mutex is still held across `Command::spawn` (load-bearing — the hello-before-insert race) | `spawn_replaces_a_terminal_records_live_child_without_a_zombie` (`#[cfg(unix)]`) |

Notes:

- **The crash boundary (W-02 — the story's crux) and its determinism:**
  the kill is gated on BOTH workers reaching `running` (the hello
  round-trip — the registry's record exists before the kill can land);
  the cleanup wait is the sweeper's exit-detection (the `try_wait` over
  the child, 250 ms cycle) with the stall path (3 s window) as the
  backstop — either finds the death inside the budget. B's survival is
  proven past the stall window (5 s > 3 s): its heartbeats (300 ms) are
  exactly the liveness the sweeper reads. The server's survival is the
  serve child itself (`try_wait` — alive) + answering `ping`/`status`.
- **The server cannot push (D32's documented deviation):** the E7S1
  channel is request/response with the server as the answering side —
  there is no server→worker push on an open connection. The server's
  directives (stop, idle-stop) ride on the heartbeat ANSWER
  (`{stop, reason}`); a worker asked to stop learns it at its next
  heartbeat (the interval knob). p4's `ipcLink` is bidirectional; the
  lean equivalent stays inside the settled E7S1 contract (the brief:
  "do NOT stand up a second socket/protocol") — the latency is bounded
  by the heartbeat interval + the 250 ms sweeper cycle, and the crash
  path needs no directive at all (the sweeper's exit-detection is
  immediate).
- **The idle timeout's value (D33 — documented):** 5 min (300 s) — p4's
  `IDLE_MS` in `server.ts` verbatim. Why: p4's worker idles when no
  session run has touched it for `workerIdleMs` (the same default);
  pi-rust's E7S4 worker has no run trigger yet (the control CLI's runs
  are E7S5), so every worker is "idle" by activity — 5 min keeps a
  spawned worker alive across the typical interactive gap and matches
  the reference number; the e2e proves the mechanism at 1.5 s.
- **The processLock choice (the brief's open question — documented):**
  a lock file in the data dir (`<data-dir>/workers/<session>.lock`)
  held by the KERNEL — POSIX `flock(LOCK_EX|LOCK_NB)` (raw ABI, the
  E7S3 rule), Windows an exclusive `CreateFileW` (share mode 0, raw
  ABI). Both release at ANY process exit (even SIGKILL — no stale-file
  problem, no pid-liveness check needed), both block a second holder
  for the worker's `--lock-wait` (default 30 s — p4's start-timeout
  shape) and then fail naming the lock (W-08/W-18/W-19). The store's
  own locking was NOT used: JSONL v3 has none (D26b) and adding one
  would rewrite the store (E7S7's concern).
- **Windows runtime verification (CI — no cross-compile on this host):**
  the hard kill is `taskkill /PID <pid> /F` (the E7S3 lesson — there is
  NO `kill.exe` on windows-latest); liveness/readiness ride the channel
  (no `ps`/`/proc`); the Windows lock path (`CreateFileW` raw ABI) and
  the ctrl-c stop path compile here and ride CI (the flock path is
  unit-tested on POSIX — W-18/W-19).
- **The `__worker` mode's boot content (documented deviation):** the
  worker boots the agent runtime's SESSION handle through `session.rs`
  (the JSONL v3 store — the same store code the CLI runs on; the file
  is created/loaded, counted in `status`) and lives the lifecycle
  (hello → heartbeat → directives → bounded close). Wiring the full
  agent loop (`Core`, model drivers, tools) into a worker RUN is the
  E7S5/E7S6 follow-up the control CLI's run trigger needs — p4's worker
  content is plugin hosting; pi-rust's equivalent (the agent runtime)
  is reused through `session.rs` here and grows its run surface with
  E7S5 (the brief: "do NOT re-implement the runtime" — nothing was;
  the runtime's run surface simply has no trigger yet in E7S4).
- **Residuals (the report's list, pinned here):** the graceful
  worker-stop-on-server-close (p4's runner close — E7S4 kills the
  workers with the server; a supervised stop reaches them via the
  process group anyway — the E7S3 shape); the stop-directive latency
  (the heartbeat interval); the worker-control commands are the
  INTERNAL IPC surface (E7S5's control CLI wraps the user-facing
  semantics); the lock FILES persist on disk (an inode nobody holds —
  E7S6's layout may revisit); the session-file naming
  (`<session>.jsonl` vs the store's `timestamp_id.jsonl` — the id
  lookup lands with E7S7).
- **The fix-round-1 resync (W-25…W-27 — the bug review's #1/#2/#3):**
  the worker's heartbeat loop RESYNCS on any connection-level `request`
  error — drop the `ChannelClient`, reconnect, re-`worker.hello`: a
  fresh buffer kills the one-answer-behind desync (a timed-out answer
  landing after the deadline poisons the persistent buffer — the next
  request consumes it and fails the id check forever); a refused
  re-hello (the server restarted — no record of the worker) is the
  DESIGNED stale-worker exit (non-zero); the reconnect itself failing
  is a silence sample (the loop retries; the gone-probe catches a
  truly gone server at once). The server-silence clock starts at the
  FIRST failure (the reset-on-success stays) — the p4
  `SERVER_SILENCE_MS` close is reachable. The E7S1 `ChannelClient` is
  NOT touched (settled foundation) — the fix is entirely E7S4-side.
  The regressions drive the REAL `__worker` under a CONTROLLED server
  (a test-owned `ServerChannel` whose handler is the test's) — the
  worker is a child of the test, so its exit code is the observable.
- **The replacement reap (W-28/W-29 — the bug review's #4):** `spawn`
  kills + bounded-wait-reaps (500 ms grace) a terminal record's live
  child BEFORE replacing it — `Child`'s Drop neither kills nor waits,
  so the pre-fix `insert` left a zombie the server never reaps + an
  unkillable worker holding the session's lock (the restart-style
  control loop's window, hit on every restart). An unkillable child
  (a kernel edge) is logged and dropped un-reaped rather than stalling
  every spawn.