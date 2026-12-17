# E7S1 Socket channel (p4 server architecture foundation)

Test files: `tests/e7s1_socket_channel.rs` (+ the in-crate unit suites in
`src/server/framing.rs`, `src/server/channel.rs` (POSIX), `src/server/pipe.rs`
(Windows) and `src/server/mod.rs` `mod tests` — their homes; rows T-06…T-10
cross-reference them)
Issue: E7S1 (`docs/epics.md` — Epic E7, Milestone M18; ADR 0008 D23–D26;
scoping report `docs/parity/2026-12-15-p4-scoping.md`; branch
`feat/e7s1-socket-channel`, PR pending)

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| T-01 | e2e connect/ask/answer over a real socket             | fresh data dir; `ServerChannel::take`; `serve` with the ping/boom handler on a scoped thread; client connect + requests over the wire | the ping answers (`data.pong` echoes `params.n`), `boom` answers the typed error, an unknown command answers a typed unknown-command error; the data dir is 0700 (POSIX) and the channel is a socket file at `<data-dir>/server.sock` (POSIX); several requests ride one connection; `stop` + `release` leave nothing behind | `e2e_connect_ask_answer_over_a_real_socket` (linux + macos + windows — the story's acceptance e2e) |
| T-02 | The lock: a second instance detects the running server | a taken + serving channel; a second `ServerChannel::take` on the same data dir                        | the second take is `Take::Held` (the connect probe / the pipe's first-instance lock answers); the running server keeps answering            | `e2e_second_instance_detects_the_running_server`   |
| T-03 | The lock: stale cleanup (POSIX)                       | a killed holder's socket file (bound, listener dropped — the file stays, nobody listens); `take_with` with `stale_after: 0` | the dead file is cleaned up and the take proceeds; the new channel answers (the wait-out mechanics with a nonzero threshold are unit-tested — T-08) | `e2e_stale_lock_is_cleaned_up` (`#[cfg(unix)]` — Windows pipes carry no stale state) |
| T-04 | The exchange shape: no holder                         | `exchange` against a data dir with no server                                                           | `Exchange::NobodyHeld` (p4's `none`)                                                                                                         | `e2e_exchange_without_a_holder_is_nobody`          |
| T-05 | The wire: nested + unicode params end to end          | an echo handler over a real socket; params with unicode + an embedded newline + nested nulls          | the params round-trip byte-exact through the NDJSON framing (serde's escape rules hold end to end)                                          | `e2e_framing_round_trips_nested_and_unicode_params` |
| T-06 | Unit: framing round-trips + malformed lines           | `src/server/framing.rs` `mod tests` (11 tests)                                                         | request/response round-trips (uuid ids, nested/unicode params, explicit-null vs absent `data`); `\r` stripped; the bridge envelope shapes field-for-field (`{id, type:response, command, success, data\|error}`); 15 malformed lines are typed errors (blank/non-object/no id/no type/params not an object/failed-without-error/…) | `framing::tests::*`                                |
| T-07 | Unit: the POSIX lock mechanics                        | `src/server/channel.rs` `mod tests`                                                                    | take places the socket in a 0700 dir leaving nothing but `server.sock`; a second take sees `Held`; a dead holder's file is cleaned up; a fresh dead file is re-probed to `stale_wait` then cleaned; a non-socket file is refused (not removed); release removes only its own file (dev+ino guard) | `channel::tests::*` (take/held/stale/wait-out/not-socket/release) |
| T-08 | Unit: exchange shapes + malformed-line handling       | `src/server/channel.rs` `mod tests`                                                                    | `exchange` with no holder → `NobodyHeld`; a silent holder → `TimedOut` (the one-deadline rule); a serve e2e over a real socket; a request line with a readable id but no valid shape gets a typed error answer and the connection survives; unparseable garbage without an id is dropped (corelog) with the connection alive | `channel::tests::*`                                |
| T-09 | Unit: the provisional data dir + 0700                 | `src/server/mod.rs` `mod tests`                                                                        | `data_dir_from` per host branch (XDG / macOS / LOCALAPPDATA + `pi-rust`); `socket_path` is the p4 name; `MAX_SOCKET_PATH_BYTES` 108/103; `ensure_data_dir` is private (0700) and idempotent | `server::tests::*` (4 tests)                       |
| T-10 | Unit: the Windows pipe channel                        | `src/server/pipe.rs` `mod tests` (`#[cfg(windows)]` — CI only; cross-checked for `x86_64-pc-windows-msvc` on the Linux host: `cargo check` 0 warnings + clippy clean) | the pipe name is the p4 `pipeOf` shape (lowercased-path SHA-256, 32 hex, case-insensitive); take → second take `Held` → take-after-release wins again; serve e2e over a real pipe; `exchange` without a holder → `NobodyHeld` | `pipe::tests::*` (4 tests)                          |

Notes:

- **Windows runtime verification**: the pipe code paths are cross-compile-verified
  (check + clippy, `x86_64-pc-windows-msvc`) but were NOT run on a Windows host
  during E7S1 (none available) — the CI matrix is the first runtime pass. The
  riskiest untested path is `stop()`'s `CancelIoEx` + wake-connect; the design is
  recorded in `src/server/pipe.rs` (module docs).
- **Key proof deferred** (documented deviation): p4's `local-pipe.ts` holder
  key/nonce proof (anti name-squat by another user) is a hardening follow-up
  (E7S2/E7S6). Until then a squatted pipe name is reported as `Take::Held`
  (p4 reports the same — "another process holds the pipe's name").
- **One connection at a time** (Windows): the pipe channel serves connections
  serially (single pipe instance); libuv/p4 serve concurrently (overlapped IO +
  a handle pool) — raising that is an E7S2 concern, documented in `pipe.rs`.
- **Short paths**: a data dir whose socket path exceeds `MAX_SOCKET_PATH_BYTES`
  (108 Linux/Android, 103 elsewhere) fails with a typed error naming E7S6 —
  p4's symlink short path is E7S6's, not this story's.
- **Out of this story** (per the epic): the server daemon (E7S2), supervisor
  (E7S3), forked workers (E7S4), control CLI (E7S5), file layout (E7S6),
  session-store bridge (E7S7); no HTTP, no token, no multi-user ACL.