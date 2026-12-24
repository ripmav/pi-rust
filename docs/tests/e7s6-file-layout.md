# E7S6 File layout / `paths` (p4 server architecture — the layout slice)

Test files: `tests/e7s6_file_layout.rs` (+ the in-crate unit suites in
`src/server/layout.rs`, `src/server/shortlink.rs`, `src/server_cli.rs`,
`src/server_control.rs` `mod tests` — their homes; rows L-06…L-08, L-10
cross-reference them)
Issue: E7S6 (`docs/epics.md` — Epic E7, Milestone M18; ADR 0008 D24;
design decisions M-1…M-5 in the WP brief — made; the p4 reference:
`apps/roam/src/local-socket.ts` + `apps/roam/src/files.ts` +
`packages/env/docs/paths.md`; branch `feat/e7s6-file-layout`, PR pending)

## The mapping (as implemented — the design decision, not a re-decision)

pi-rust is its OWN tool: the family folder is **`pi-rust`** (M-1 — never
squats p4's `Pi`/`pi` family); pi-rust's existing path conventions win
where they exist (the story: "mapped to pi-rust paths").

| kind   | macOS                               | Linux                                | Windows                                    | content                                          |
| ------ | ----------------------------------- | ------------------------------------ | ------------------------------------------ | ------------------------------------------------ |
| config | `~/.pi/agent` (the agent dir — upstream compat, UNCHANGED) | same | same | settings/auth/models/mcp + the session store `<agent-dir>/sessions` (D26b) |
| data   | `~/Library/Application Support/pi-rust` | `$XDG_DATA_HOME/pi-rust` (default `~/.local/share/pi-rust`) | `%LOCALAPPDATA%\pi-rust` (default `<home>\AppData\Local\pi-rust`) | `server.sock`, `supervisor.pid`, `stop.request`, the server state — created 0700 |
| state  | `~/Library/Logs/pi-rust`            | `$XDG_STATE_HOME/pi-rust` (default `~/.local/state/pi-rust`) | `%LOCALAPPDATA%\pi-rust\logs` | NONE — mapped + reported, NOT created (M-3)      |
| cache  | `~/Library/Caches/pi-rust`          | `$XDG_CACHE_HOME/pi-rust` (default `~/.cache/pi-rust`) | `%LOCALAPPDATA%\pi-rust\cache` | NONE — mapped + reported, NOT created (M-3)      |

The XDG variables move their kind when ABSOLUTE; unset/empty/relative →
the default (p4 `paths.md`). macOS reads NO variable (Finder-launched
apps do not see shell vars — one place for GUI + Terminal). Windows:
`LOCALAPPDATA` counts. `--data-dir` (and the agent/session-dir flags)
override the resolution — they win (`--data-dir` moves the DATA kind
alone; state/cache stay canonical — pi-rust has no p4 `--dir`-style
all-kinds-in-one-folder mode).

**The p4 divergences (documented, per the WP):**

1. **Family `pi-rust`, not `Pi`/`pi`** (M-1) — pi-rust never squats p4's
   family folders.
2. **The session store stays in the agent dir** (M-2 — the biggest one):
   p4 puts a Pi's stores in its DATA kind; pi-rust's store is the
   upstream-compat agent dir (`<agent-dir>/sessions`, JSONL v3, D26b —
   the config kind IS `~/.pi/agent`, unchanged). The layout maps p4's
   four kinds onto pi-rust's EXISTING conventions, not the other way.
3. **State/cache mapped + reported, NOT created** (M-3): the resolver
   defines all four roots (pure, testable, reported by `paths`); pi-rust
   CREATES only config (the agent dir — already) + data. Nothing writes
   to state/cache yet (the server log is a separate feature, out of
   E7); `paths` reports the roots so the layout is complete + honest.
4. **Windows symlink = documented no-op**: the pipe name is a
   fixed-length hash of the socket path (`src/server/pipe.rs`) — no
   `sun_path` limit, no link needed; the short-link mechanism is
   POSIX-only (`src/server/shortlink.rs` is `cfg(unix)`). L-05 asserts
   the deep-dir case works directly on Windows.
5. **The take's fit decision prices the temporary name** (the p4
   `checkSocketPaths` rule, "a take's temporary names (13 bytes)
   included"): p4's longest socket name (`supervisor.sock`, 15) outlives
   its 13-byte temporary, so checking the socket name covers both;
   pi-rust's temporary (`.pi-tmp-<8hex>-server.sock`, 28) is LONGER than
   its only socket name — so `bind_address` (the take's resolver) checks
   socket AND temporary budgets on the DIRECT path, while the client
   resolver (`socket_address`) checks the socket alone there. A data dir
   that fits for the socket but not the temporary takes the link too (no
   bind gap). On the LINKED path the prices SPLIT (bug-round-3, after
   bug-round-1 #6): `bind_address` (the take) refuses a link folder too
   deep for the linked TEMPORARY (17 bytes longer than the linked
   socket — the refusal is early and names the link folder's depth as
   the constraint; a shorter data dir would not help), while the shared
   `through_link` prices the linked SOCKET path alone — the client
   binds nothing but the socket (the `shortlink.rs` module doc), so the
   temporary's budget is not the client's decision (on macOS's deep
   temp root this is what keeps a deep-data-dir client able to CONNECT
   through a link whose temporary would not fit).
6. **No auto-migration of the provisional dir** (M-5): the E7S1
   provisional data dir (`<platform CONFIG>/pi-rust`) NEVER shipped
   (v1.6.0, 2026-12-17, predates E7S1) — it is orphaned; a machine that
   somehow has it keeps the folder, nothing moves (documented, no
   migration code).
7. **The link folder forces 0700 even when it exists** (p4's
   `shortLink` shape): the link folder is pi-rust's own RUNTIME folder
   (not user content), so an existing one is tightened (after the
   user-owned `lstat` check) — unlike the data/agent dirs, where an
   existing dir keeps its mode (the 0700 rule's "created privately"
   half).
8. **No libc dep for the uid checks**: p4 compares `process.getuid()`;
   pi-rust carries no libc (the house rule — the channel derives its
   errno facts from `io::Error`), so `own_uid` probes a file pi-rust
   itself creates in the temp dir (its owner IS this user by
   construction) and caches it. Same checks, no dep.

## The matrix

| ID   | Scenario                                              | Input / setup                                                                                          | Expected result                                                                                                                              | Test name                                          |
| ---- | ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| L-01 | e2e the socket short-path symlink (A3, POSIX)         | a data dir deep enough to exceed `MAX_SOCKET_PATH_BYTES` (the final segment NOT pre-created — `serve` makes it); a private 0700 `$XDG_RUNTIME_DIR` stand-in; `serve` in the background; every `pi-rust` call carries the test env + temp-file captures + a bounded wait | `serve` binds through the link and becomes ready; `status`/`list`/`paths` answer THROUGH the link; the link is `<link folder>/pi-rust/<sha256(data)[..16]>` → the data dir (the name is the hash contract, pinned from outside) — the folder is the `$XDG_RUNTIME_DIR` stand-in on Linux, the REAL per-user temporary folder on macOS (`getconf DARWIN_USER_TEMP_DIR` — macOS reads NO variable, bug-round-1 L-01; the link is removed after the test); the link folder is a 0700 dir; the socket file lives in the REAL data dir (the link holds no state); the data dir pi-rust created is 0700 (A2); `paths` reports the deep data dir + the home-default state/cache (M-3: not created) | `e2e_a_deep_data_dir_serves_and_answers_through_the_short_link` (`#[cfg(unix)]`) |
| L-02 | e2e the SUPERVISED surface on the deep path           | the same deep-dir setup with `start`/`stop` (the E7S5 control CLI)                                     | cold `start` serves through the link (the confirmation names the pid; the chain creates the deep data dir privately); `status` answers; the pid file lives in the deep data dir (the contract's name); `stop` takes the chain down (exit 0, "the server stopped", the pid file gone, no server answers after) | `e2e_a_supervised_start_and_stop_round_trip_through_a_deep_data_dir` (`#[cfg(unix)]`) |
| L-03 | e2e `paths`/`status` report the canonical layout (A4) | a foreground `serve` in fresh dirs; the child env carries the test's HOME (+ USERPROFILE + LOCALAPPDATA on Windows — the product's Windows env reads, bug-round-1 L-03; the runner's real values removed/overridden so the defaults are the pinned ones under the test HOME) | `status` carries `data_dir`/`agent_dir`/`state_dir`/`cache_dir` (the E7S6 kinds, additive to the E7S2 field set); `paths` carries all four + `settings_path`/`mcp_path`/`auth_path` (under the agent dir — M-2) + `store_path`/`store_roots` + `socket` + `pid_file`; state/cache are the platform defaults under the test HOME and are NOT created (M-3); the human form carries the `state`/`cache`/`pid file` rows | `e2e_paths_and_status_report_the_canonical_layout` (cross-platform) |
| L-04 | e2e the data-dir refusals (A2)                        | `serve --data-dir <home>` (the child env carries USERPROFILE on Windows — the product's Windows `home_dir()` reads it, bug-round-1 L-04); (POSIX) `serve --data-dir /`; (Windows) `serve --data-dir C:\` | exit 1 each (the repo convention), BEFORE any create/bind (the refusal runs before `ensure_agent_dir`'s create — bug-round-2: on Windows `create_dir("C:\")` fails ACCESS_DENIED (os error 5) instead of AlreadyExists, so an ensure-first order never reached the typed refusal): the refusal names the case ("home dir"/"filesystem root" + "must be a directory of pi-rust's own" — p4's `checkOwnPlace`) | `e2e_home_and_root_data_dirs_are_refused` (cross-platform; the `/` arm `#[cfg(unix)]`, the `C:\` arm `#[cfg(windows)]`) |
| L-05 | e2e the Windows documented no-op                      | a deep data dir (past every POSIX limit) + `serve` on windows-latest                                   | the server serves DIRECTLY (the pipe name is a fixed-length hash — no `sun_path` limit, no link); `paths` reports the deep data dir + the socket's logical path | `e2e_a_deep_data_dir_works_on_windows_without_a_link` (`#[cfg(windows)]`) |
| L-06 | Unit: the pure resolver (A1)                          | `src/server/layout.rs` `mod tests` — `layout_from`/`roots_from` over explicit inputs (no process env) | the host branch resolves the mapping table (Windows: LOCALAPPDATA + `logs`/`cache` below; macOS: the Library folders, NO variable read; POSIX: the XDG base dirs); an absolute var MOVES its kind alone; empty/relative/unset → the default; `layout.config` IS the given agent dir (M-2 — never derived); `data_dir_for(Some)` = the flag WINS | `roots_follow_the_host_branch_and_the_xdg_semantics` + `layout_from_carries_the_agent_dir_as_config` + `data_dir_for_gives_the_flag_the_precedence` |
| L-07 | Unit: the 0700 rule + the refusals (A2)               | `src/server/layout.rs` `mod tests` — `ensure_data_dir` over a fresh dir; `check_own_place` (the PURE form — the home given, no process env) | a dir pi-rust creates is 0700 + idempotent; an existing dir KEEPS its mode; the home dir and a filesystem root are refused ("must be a directory of pi-rust's own"); a normal dir passes; an unset home skips the home check (the root check stays); a NOT-yet-existing dir SKIPS the check (best-effort — the first-run create still works, bug-round-2); on Windows the drive-root refusal fires from `ensure_data_dir` BEFORE the create (bug-round-2) | `ensure_data_dir_is_private_and_idempotent` + `check_own_place_refuses_home_and_root` + `check_own_place_skips_a_not_yet_existing_dir` + `the_drive_root_refusal_fires_before_the_create_on_windows` (`#[cfg(windows)]`) |
| L-08 | Unit: the short-link mechanism                        | `src/server/shortlink.rs` `mod tests` — the pure core (`socket_address_in`/`bind_address_in`/`short_link_in`) over private temp roots | a fitting path resolves unchanged (no folder needed); an over-long path resolves through the link (the address carries the socket's name + fits; the link is the hash-named symlink to the dir; the folder is 0700; idempotent); the link is made atomically (temp + rename — no `.pi-link-*` leftovers) and REMADE when it points elsewhere; a public parent / a squatted (file) folder is refused (p4's `checkPrivate` + the `lstat` uid checks); an over-long path with no folder is the typed error (the bytes, the limit, "shorter path"); the take's resolver prices the temporary budget (a socket-fits-but-temporary-doesn't dir takes the link while the client connects directly — the root is a SHALLOW `/tmp` base, bug-round-3: the linked-temporary window is unreachable under macOS's deep `$TMPDIR`); the LINKED path SPLITS the price (bug-round-1 #6 scoped to the take by bug-round-3): the take refuses a link folder too deep for the linked TEMPORARY, the client refuses one too deep for the linked SOCKET — truthfully, naming the link folder's depth, early, no folder made (pinned at the MAX−29 take window / MAX−28 both-resolvers boundary); the link folder follows `$XDG_RUNTIME_DIR` (absolute) / macOS's user temp | `socket_address_returns_a_fitting_path_unchanged` + `socket_address_resolves_an_over_long_path_through_the_link` + `short_link_is_made_atomically_and_remade_when_wrong` + `a_squatted_link_folder_or_public_parent_is_refused` + `an_over_long_path_without_a_link_folder_is_the_typed_error` + `bind_address_prices_the_temporary_budget_too` + `the_linked_temporary_is_priced_too` + `the_macos_link_folder_is_the_user_temp_family` / `the_posix_link_folder_follows_xdg_runtime_dir` |
| L-09 | Unit: the channel integration                         | the E7S1 suite (regression — short dirs bind DIRECTLY, the E7S1 path unchanged) + L-01/L-02 (the link path e2e); `exchange`/`ChannelClient::connect` resolve through `socket_address` (the worker's IPC rides the same resolution) | a short-dir take binds exactly as before (the e7s1 suite green — no regression); the deep-dir take binds through the link (L-01: serve ready + the socket in the real dir); the clients connect through the link (L-01/L-02: status/list/paths/start-check all answer) | the e7s1 suite (regression) + L-01/L-02 (the link path) |
| L-10 | Unit: the reporters (A4)                              | `src/server_cli.rs` + `src/server_control.rs` `mod tests` — the payload/handler suites over the new `Layout`-holding hold | the `status` payload carries `state_dir`/`cache_dir` (additive); the `paths` payload carries the four kinds + `pid_file` (+ the E7S5 set); the human `paths` form carries the `state`/`cache`/`pid file` rows; the human `status` form carries the `state`/`cache` rows; a missing field still renders `-` | `the_status_payload_has_the_documented_field_set` + `the_list_and_paths_handlers_answer_the_control_surface` + `the_paths_human_format_is_aligned_rows` + `the_status_client_formats_human_readable` |
| L-11 | The CLI help stays byte-exact                         | `tests/cli_help.rs` (existing) — `pi-rust --help` vs the `docs/cli-reference.md` fence                 | the fence is UNCHANGED (the top-level help never named the provisional dir; the subcommand help strings — not fenced — now name the canonical data dir) | `cli_reference_matches_help_output` (existing)     |
| L-12 | e7s1–e7s5 regression (the resolution change)          | the full e7 suites (their data-dir resolution now goes through `layout::data_dir*` — every e2e drives `--data-dir`, so the managed runs never touch the real home dir) | every suite green (the lock/start-check/worker/control paths unchanged — only the DEFAULT resolution moved) | the e7s1…e7s5 suites (existing)                    |
| L-13 | e2e the HOME-less `serve` (bug-round-1 #4)             | a foreground `serve --data-dir <dir> --agent-dir <dir>` in a child env with HOME/USERPROFILE STRIPPED (the systemd/cron/stripped-env shape) | the server SERVES (the layout resolution is LAZY — the flag wins, home is not hard-required; pre-fix the eager `resolve` died with "resolving the home dir ($HOME unset)"); `status` answers; the REPORTED state/cache kinds degrade to null (nothing creates or reads them — M-3) | `e2e_serve_with_an_explicit_data_dir_needs_no_home` (`#[cfg(unix)]`) |
| L-14 | e2e the stop-wake with the link deleted (bug-round-1 #5) | a deep data dir + the runtime stand-in → `serve`/`start` → DELETE the short link mid-run → (a) SIGTERM the serve child DIRECTLY (unsupervised — no external connector), (b) `stop` (supervised) | the server exits GRACEFULLY either way: the wake re-resolves (the hash name is deterministic — a remake is not stale), the socket file is RELEASED (exit 0; the hard-kill signature is a stale file + a process that never exits). NOTE: the supervised stop CLI's own ping probe (100 ms) also re-resolves + wakes the loop, so (b) holds without the retry — (a) is the discriminating pin | `e2e_sigterm_exits_gracefully_when_the_link_was_deleted` + `e2e_stop_wakes_the_server_even_when_the_link_was_deleted` (`#[cfg(target_os = "linux")]`) |

Notes:

- **The symlink mechanics (the p4 port, `src/server/shortlink.rs`):** the
  link is `<linkFolder>/<first 16 hex of sha256(dataDir)>` → a symlink to
  the data dir, made ATOMICALLY (a `.pi-link-<uuid12>` temp + rename —
  another process never sees it missing or half made) in a folder created
  0700 whose PARENT is checked private first (p4's `checkPrivate`: the
  owner + no group/other bits — `$XDG_RUNTIME_DIR`/the macOS per-user temp
  are 0700 by their systems' rules; a variable may still name another).
  The folder itself must be a user-owned DIRECTORY (the `lstat` uid check
  — a symlink/file there was not made by pi-rust) and is tightened to
  0700 (divergence 7). Binding through the link creates the socket file
  in the REAL 0700 data dir (symlinks resolve at the filesystem level —
  the temp bind, the guard, the placed file all land there); the socket
  file stays the lock, the link holds no state, and any process of the
  user remakes it when missing or wrong. Trust holds because the connect
  permission is checked against the RESOLVED file + dir, and the link
  name is an unpredictable hash inside a user-private folder.
- **The link folder:** macOS `getconf DARWIN_USER_TEMP_DIR`/`pi-rust`
  (the per-user temp — emptied at boot, its daily cleanup never removes
  links; asked ONCE, a failure kept, no `TMPDIR` fallback — p4's shape);
  else `$XDG_RUNTIME_DIR` when an absolute path → `$XDG_RUNTIME_DIR/pi-rust`;
  else none (the typed refusal). The family name is `pi-rust` (divergence
  1 — p4 uses `pi`).
- **The harness (the e7s2/e7s5 patterns):** every `pi-rust` invocation
  carries the TEST's env (HOME + the private runtime stand-in move the
  layout under the test's dirs; on Windows the child carries the test's
  USERPROFILE + LOCALAPPDATA — the product's Windows env reads,
  bug-round-1 L-03/L-04; the runner's XDG data/state/cache vars are
  removed so the reported defaults are the pinned ones) and captures
  stdout AND stderr through temp files with a BOUNDED
  wait (the e7s5 bug-5 rule). The test process's OWN env is never mutated
  (no `set_var` races — every env decision travels on the child
  `Command`). The deep dir is built up to (but not including) the final
  segment — `serve`/`supervise` create that one privately (the A2
  assertion). The [`Cleanup`] guard runs only while unwinding (a bounded
  `stop` + the pid-file backstop + the direct child's kill + the temp
  root's removal — a failed test leaves no orphaned chain, no litter).
- **The pure core is testable without process env:** the resolver's
  branches + the XDG semantics live in `layout_from`/`roots_from` (given
  inputs); the link mechanics in `socket_address_in`/`bind_address_in`/
  `short_link_in` (the folder given); the refusals in `check_own_place`
  (the home given). The env wrappers (`resolve`/`data_dir`/
  `socket_address`/`bind_address`) are thin — the e2e drives them through
  the binary.
- **A test-isolation fix this story needed:** `e5s21_expand_tilde`
  (`src/config.rs`) set `HOME` to a fake and restored it afterwards —
  any later reader of `$HOME` in the suite raced it (the layout tests
  read it). The restore is now a DROP GUARD (bug-round-1 #8): a failing
  assert mid-test leaves HOME=fakehome for the rest of the lib-test
  process — the guard restores on EVERY exit path, panics included (the
  layout tests are env-independent on top — they pass either way).
- **Windows runtime verification**: the Windows surface of this story is
  the documented no-op (L-05 — the deep dir works directly; the pipe name
  is a hash) + the layout reporting (L-03 — the LOCALAPPDATA-default
  branch). The Windows pipe code is unchanged; `src/server/pipe.rs`
  carries the cross-reference. The `x86_64-pc-windows-msvc` cross-check
  is blocked on this host by `aws-lc-sys`'s C build (no MSVC C toolchain
  for the target — the environment limit E7S5 recorded), so the one
  `#[cfg(windows)]` test (L-05) was verified structurally: it mirrors
  the unix deep-dir test line-for-line through the SAME cross-platform
  helpers (root/TestEnv/spawn_serve/wait_ready/Cleanup/run_cli — all
  type-checked and run here) and adds no windows-sys call sites (the
  pipe code is untouched — docs only). windows-latest CI is the first
  RUNTIME pass (the E7S1/E7S3/E7S5 posture).
