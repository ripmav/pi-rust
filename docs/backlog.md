# Backlog

Open work that is not yet an epic story. **Convention:** the backlog always lives
in this file (`docs/backlog.md`) — one entry per item, each linked to its GitHub
issue/PR.

## Open

### Windows named-pipe channel IO hangs

- **Issue:** [#277](https://github.com/ripmav/pi-rust/issues/277)
- **What:** the `#[cfg(windows)]` named-pipe channel (`src/server/pipe.rs`, E7S1)
  never fires its IO deadline on `windows-latest` — a client read blocks past its
  deadline. Four `server::pipe::tests` hang and a fifth never runs, so the Windows
  job is cancelled at its 25-minute limit. Likely a production bug as well:
  `serve` uses this channel on Windows.
- **Gate (temporary):** the five serve-based tests are `#[ignore]`d on E7S1
  (commit `0d0efd0`, PR #269) until the IO is fixed — un-ignore when it is.
- **Fix:** investigate the named-pipe read/write deadline, the slice-time-out and
  the `stop()` wake path in `pipe.rs`; validate on `windows-latest`.