# E7S1 Socket channel (p4 server architecture foundation)

Test files: `tests/e7s1_socket_channel.rs` (+ the in-crate unit suites in
`src/server/framing.rs`, `src/server/channel.rs` (POSIX), `src/server/pipe.rs`
(Windows) and `src/server/mod.rs` `mod tests` — their homes; rows T-06…T-10
cross-reference them)
Issue: E7S1 (`docs/epics.md` — Epic E7, Milestone M18; ADR 0008 D23–D26;
scoping report `docs/parity/2026-12-15-p4-scoping.md`; branch
`feat/e7s1-socket-channel`, PR pending)

**E7S6 update:** the provisional data-dir resolver this story carried
(`provisional_data_dir`/`data_dir_from`, `src/server/mod.rs`) was REPLACED
by the canonical layout (`src/server/layout.rs` — the resolver tests moved
there; the matrix row is E7S6's L-06 in
[`e7s6-file-layout.md`](./e7s6-file-layout.md)); `socket_path`/
`MAX_SOCKET_PATH_BYTES`/`ensure_data_dir` stay in `server::tests` (T-09's
other rows). The channel's take/`exchange`/`ChannelClient::connect` now
resolve the bind address through the E7S6 short link
(`src/server/shortlink.rs` — a too-long path binds/connects via a
hash-named link; the pure too-long error is replaced by the fits-or-link
check); the suite's SHORT-temp-dir convention is unchanged (the e7s6 e2e
drives the deep case).

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| T-01 | e2e connect/ask/answer over a real socket             | fresh data dir; `ServerChannel::take`; `serve` with the ping/boom handler on a scoped thread; client connect + requests over the wire | the ping answers (`data.pong` echoes `params.n`), `boom` answers the typed error, an unknown command answers a typed unknown-command error; the data dir is 0700 (POSIX) and the channel is a socket file at `<data-dir>/server.sock` (POSIX); several requests ride one connection; `stop` + `release` leave nothing behind | `e2e_connect_ask_answer_over_a_real_socket` (linux + macos + windows — the story's acceptance e2e) |
| T-02 | The lock: a second instance detects the running server | a taken + serving channel; a second `ServerChannel::take` on the same data dir                        | the second take is `Take::Held` (the connect probe / the pipe's first-instance lock answers); the running server keeps answering            | `e2e_second_instance_detects_the_running_server`   |
| T-03 | The lock: stale cleanup (POSIX)                       | a killed holder's socket file (bound, listener dropped — the file stays, nobody listens); `take_with` with `stale_after: 0` | the dead file is cleaned up and the take proceeds; the new channel answers (the wait-out mechanics with a nonzero threshold are unit-tested — T-08) | `e2e_stale_lock_is_cleaned_up` (`#[cfg(unix)]` — Windows pipes carry no stale state) |
| T-04 | The exchange shape: no holder                         | `exchange` against a data dir with no server                                                           | `Exchange::NobodyHeld` (p4's `none`)                                                                                                         | `e2e_exchange_without_a_holder_is_nobody`          |
| T-05 | The wire: nested + unicode params end to end          | an echo handler over a real socket; params with unicode + an embedded newline + nested nulls          | the params round-trip byte-exact through the NDJSON framing (serde's escape rules hold end to end)                                          | `e2e_framing_round_trips_nested_and_unicode_params` |
| T-06 | Unit: framing round-trips + malformed lines           | `src/server/framing.rs` `mod tests` (12 tests)                                                         | request/response round-trips (uuid ids, nested/unicode params, explicit-null vs absent `data`); `\r` stripped; the bridge envelope shapes field-for-field (`{id, type:response, command, success, data\|error}`); 15 malformed lines are typed errors (blank/non-object/no id/no type/params not an object/failed-without-error/…); `Request::new` debug-asserts object params (fix-round-1 #12) | `framing::tests::*`                                |
| T-07 | Unit: the POSIX lock mechanics                        | `src/server/channel.rs` `mod tests`                                                                    | take places the socket in a 0700 dir leaving nothing but `server.sock`; a second take sees `Held`; a dead holder's file is cleaned up; a fresh dead file is re-probed to `stale_wait` then cleaned; a non-socket file is refused (not removed); release removes only its own file (dev+ino guard); the guard drop removes only its own guard file — BOTH branches unit-tested deterministically (same module, no threads): a foreign-token guard SURVIVES the drop, the matching-token twin is removed (fix-round-2 #5); the guard age-takeover threshold is `max(guard_wait, stale_wait + 500 ms margin)` so a tight-margin policy cannot be taken over mid-hold (fix-round-2 #3); `take_with` enforces `guard_wait > stale_wait` with a typed error (fix-round-1 #4) | `channel::tests::*` (take/held/stale/wait-out/not-socket/release/policy/guard-token/takeover-margin) |
| T-08 | Unit: exchange shapes + malformed-line handling       | `src/server/channel.rs` `mod tests`                                                                    | `exchange` with no holder → `NobodyHeld`; a non-socket file at the path → `NobodyHeld` (ENOTSOCK/ECONNREFUSED — fix-round-1 #9; macOS reports ENOTCONN, errno 38 THERE — fix-round-3); a silent holder → `TimedOut` (the one-deadline rule); an over-cap line (`MAX_LINE_BYTES` without `\n`) is answered with a typed error, the connection closes and the server survives (fix-round-1 #5) — the answer is `\n`-terminated, else it is EOF to the crate's own clients (fix-round-2 #1); a serve e2e over a real socket; a request line with a readable id but no valid shape gets a typed error answer and the connection survives; unparseable garbage without an id is dropped (corelog) with the connection alive | `channel::tests::*`                                |
| T-09 | Unit: the data dir + 0700                            | `src/server/mod.rs` `mod tests` (+ the resolver moved to `src/server/layout.rs` in E7S6)              | `socket_path` is the p4 name; `MAX_SOCKET_PATH_BYTES` 108/103; `ensure_data_dir` is private (0700) and idempotent. The provisional resolver's per-host-branch tests (`data_dir_from`) became the canonical layout's resolver tests in E7S6 (`src/server/layout.rs` — E7S6's L-06) | `server::tests::*` + `layout::tests::*`            |
| T-10 | Unit: the Windows pipe channel                        | `src/server/pipe.rs` `mod tests` (`#[cfg(windows)]` — CI only; cross-checked for `x86_64-pc-windows-msvc` on the Linux host: `cargo check` + `clippy --all-targets` 0 warnings — fix-round-1 extended the cross-check to the test targets, which the original check had missed) | the pipe name is the p4 `pipeOf` shape (lowercased-path SHA-256, 32 hex, case-insensitive); take → second take `Held` → take-after-release wins again; a client closing mid-answer does NOT kill the server (fix-round-1 #1); release is idempotent — no second CloseHandle on a reused value (fix-round-1 #3); an over-cap line closes the connection and the server survives (fix-round-1 #5); a silent holder times out (fix-round-1 #6 — also the first runtime check of the client slice time-out); a panicking handler answers a typed error and the server survives (fix-round-1 #7); serve e2e over a real pipe; `exchange` without a holder → `NobodyHeld` | `pipe::tests::*` (9 tests)                          |

Notes:

- **Windows runtime verification**: the pipe code paths are cross-compile-verified
  (check + clippy, `x86_64-pc-windows-msvc`) but were NOT run on a Windows host
  during E7S1 (none available) — the CI matrix is the first runtime pass. The
  riskiest untested path is `stop()`'s `CancelIoEx` + wake-connect; the design is
  recorded in `src/server/pipe.rs` (module docs). Fix-round-1 notes: the
  cross-check now covers the TEST targets too (the original check compiled only
  the lib — the Windows test code did not compile at `fff4ff1`: `ServerChannel`
  held a raw `HANDLE` (not `Sync`) and the `Win32_Security` feature had been
  dropped although windows-sys gates `CreateFileW`/`CreateNamedPipeW` behind
  it; both fixed — fix-round-1 #3's `AtomicPtr` makes the channel `Sync`). The
  fix-round-1 `stop()`/deadline mechanics (finite 250 ms instance slice +
  `ERROR_TIMEOUT` stop re-check) and the new Windows tests get their first
  runtime pass on CI — `exchange_with_a_silent_holder_times_out` is the
  designated probe for the client slice time-out assumption (finding 6).
  Fix-round-2 notes: `exchange` now labels a write-deadline exhaustion
  `TimedOut` instead of `NobodyHeld` (a typed `WriteDeadline` marker from
  `write_line` — fix-round-2 #2; untested-by-design like the POSIX
  write-time-out half, the route runs through the same slice assumption),
  and the release-idempotency test widens the handle-reuse window to a
  burst of 16 live handles (fix-round-2 #4); both join the CI runtime pass.
  #277 fix-round notes (the Windows-hang diagnosis): the slice time-out
  assumption was **false on `windows-latest`** — a blocked client-side read
  never wakes on it (finding 6's probe hung past its 300 ms deadline), so
  the client's `connect`/`read_line`/`write_line`/`exchange` now run
  overlapped IO waited on with the real deadline (`CancelIoEx` + a bounded
  await before handle reuse); `serve` treats `ERROR_PIPE_CONNECTED` (535)
  as "already connected" (the spawn-then-connect race ended the whole loop)
  and the request newline that was missing is sent. The remaining hang —
  the e2e's second connection while the first client is still connected —
  was the single-instance serve shape: the channel is now a **handle pool**
  (`PIPE_POOL_INSTANCES` instances, one accept thread per instance, the B2
  experiment's verified shape), `stop()` cancels + wakes every instance,
  `ChannelClient` closes its handle on drop (a leaked handle wedged a pool
  slot — the hang's amplifier). The B2 diagnostic test is removed; the
  mid-answer serve test is un-ignored.
- **Bounded request lines** (fix-round-1 #5): both platforms cap a request line
  at `MAX_LINE_BYTES` (1 MiB, `src/server/mod.rs`) — an over-cap line is
  answered with a typed error (best effort) and the connection closes; the
  server survives. POSIX reads are `Take`-bounded; Windows checks `buf + chunk`
  before extending.
- **macOS/BSD probe edge** (fix-round-1 #11, inherited from p4 verbatim): on
  macOS/BSD a LIVE holder with a FULL accept queue also refuses connect
  (`ECONNREFUSED`), where Linux says `EAGAIN` (the safe take failure). The two
  are indistinguishable — a SIGSTOPped live server whose queue stays full past
  `stale_wait` can read as dead. Documented at the probe; Linux CI unaffected.
- **macOS CI fixes** (fix-round-3, run 50053185052): (a) **socket-path
  budget** — macOS allows 103 bytes (`MAX_SOCKET_PATH_BYTES`) and the CI
  runner's TMPDIR measures 49, so the tests' data dirs (TMPDIR + dir name +
  the take's 29-byte temporary `.pi-tmp-<8hex>-server.sock`) must stay ≤ 103:
  both test helpers now use short dir names (`pi-e7s1-<tag>-<6hex>` /
  `pi-e7s1-e2e-<tag>-<6hex>`, ≤ 22–24 bytes; the arithmetic is recorded at
  both helper sites). The code's typed short-path guard is unchanged — it was
  correct (the symlink short path is E7S6's); the tests now comply. (b)
  **`exchange` at a non-socket path** — macOS reports `ENOTCONN` (errno 38
  THERE; `ENOTSOCK` is 88), Linux reports `ECONNREFUSED`: both map to
  `NobodyHeld` (the mapping is additive, Linux bit-identical).
- **Key proof deferred** (documented deviation): p4's `local-pipe.ts` holder
  key/nonce proof (anti name-squat by another user) is a hardening follow-up
  (E7S2/E7S6). Until then a squatted pipe name is reported as `Take::Held`
  (p4 reports the same — "another process holds the pipe's name").
- **Concurrent connections** (Windows): the pipe channel serves up to
  `PIPE_POOL_INSTANCES` (8) clients concurrently — one pool instance each,
  one accept thread per instance (the libuv/p4 shape; the B2 experiment
  verified it on `windows-latest`). A client past the pool waits
  `ERROR_PIPE_BUSY` (the connect/exchange retries cover it); POSIX is
  unbounded (a thread per connection). The unbounded Windows shape is
  overlapped IO + IOCP — the documented upgrade path, recorded in `pipe.rs`.
- **Short paths**: a data dir whose socket path exceeds `MAX_SOCKET_PATH_BYTES`
  (108 Linux/Android, 103 elsewhere) fails with a typed error naming E7S6 —
  p4's symlink short path is E7S6's, not this story's.
- **Out of this story** (per the epic): the server daemon (E7S2), supervisor
  (E7S3), forked workers (E7S4), control CLI (E7S5), file layout (E7S6),
  session-store bridge (E7S7); no HTTP, no token, no multi-user ACL.