//! The private server channel — the foundation of the p4 server
//! architecture in pi-rust (E7S1, [ADR 0008](../../docs/adr/0008-p4-server-architecture.md),
//! Epic E7 in [docs/epics.md](../../docs/epics.md)).
//!
//! **What it is:** commands and the server talk over a **private socket,
//! not HTTP** — a unix domain socket at `<data-dir>/server.sock` on POSIX,
//! a named pipe on Windows — inside a private data directory (mode 0700;
//! the trust boundary is the OS user, so **no token** travels). The socket
//! doubles as the server's **single-instance lock**: taking it is
//! bind-on-a-temporary-name + atomic rename under a short guard, unless a
//! live process answers a connect probe; a killed holder's file is stale
//! and is cleaned up (threshold-based, the p4 `local-socket.ts` pattern).
//!
//! **Wire:** NDJSON, one JSON object per line, in the codebase's existing
//! bridge/RPC convention — [`framing`] (see there for the envelope shapes;
//! the codebase's convention wins over the shape the E7S1 brief floated).
//!
//! **File layout (E7S6 — canonical):** the data dir is the DATA kind of
//! the p4 config/data/state/cache layout mapped to pi-rust paths
//! ([`layout`] — the family folder `pi-rust` under the platform's data
//! root: `$XDG_DATA_HOME`/`~/.local/share` on Linux, `~/Library/Application
//! Support` on macOS, `%LOCALAPPDATA%` on Windows); the CONFIG kind is
//! the unchanged agent dir (`~/.pi/agent`), state/cache are mapped +
//! reported but NOT created. E7S1's provisional resolution (the platform
//! CONFIG folder) never shipped and is replaced outright — no migration
//! (M-5). Every dir pi-rust creates is 0700; the data dir refuses the
//! home dir / a filesystem root ([`layout::ensure_data_dir`]).
//!
//! **Socket short path (E7S6):** unix socket paths are length-limited
//! (~108 bytes on Linux, ~103 elsewhere — [`MAX_SOCKET_PATH_BYTES`]); a
//! data dir deeper than that binds and connects through p4's symlink
//! SHORT PATH — a hash-named link to the data dir in a user-private
//! folder ([`shortlink`]; POSIX only — the Windows pipe name is a
//! fixed-length hash, the documented no-op). A too-long path with no
//! link folder fails with a typed error naming the bytes, the limit and
//! "use a shorter data dir".
//!
//! **Out of this story (per the epic):** the server daemon (E7S2), the
//! supervisor (E7S3), forked workers (E7S4), the control CLI (E7S5) and
//! the session-store bridge (E7S7). No HTTP, no token, no multi-user
//! ACL (the Things-Layer is out of E7 entirely).
//!
//! **Where it lives:** the POSIX channel in [`channel`]
//! (`src/server/channel.rs`), the Windows pipe in [`framing`]'s sibling
//! `src/server/pipe.rs` (re-exported under the same names), the file
//! layout in [`layout`] + the socket short link in [`shortlink`]; the
//! e2e is `tests/e7s1_socket_channel.rs` + `tests/e7s6_file_layout.rs`,
//! the matrices `docs/tests/e7s1-socket-channel.md` +
//! `docs/tests/e7s6-file-layout.md`.

pub mod framing;

/// E7S4 — the worker-control IPC + the server-side worker registry
/// (D26a; D31/D32 open — assumed defaults (a)/(a)): the worker-control
/// message set riding this channel + the registry that spawns/tracks/
/// stops/cleans-up one worker per session. Pure logic (no channel dep)
/// — crate-private: the binary's `serve` daemon + the hidden `__worker`
/// mode ([`crate::worker`]) drive it; the e2e drives it through the
/// channel itself.
pub(crate) mod worker;

/// E7S6 — the canonical file layout: the p4 config/data/state/cache
/// mapping for pi-rust (the resolver + the 0700/refusal rules — see the
/// module's mapping table).
pub mod layout;

/// E7S6 — the socket short-path symlink (the p4 `local-socket.ts`
/// mechanism; POSIX only — the Windows pipe name is a fixed-length
/// hash, the documented no-op).
#[cfg(unix)]
mod shortlink;

#[cfg(unix)]
mod channel;
#[cfg(unix)]
pub use channel::{exchange, ChannelClient, Exchange, LockPolicy, ServerChannel, Take};
#[cfg(unix)]
pub use shortlink::socket_address;

#[cfg(windows)]
mod pipe;
#[cfg(windows)]
pub use pipe::{exchange, ChannelClient, Exchange, LockPolicy, ServerChannel, Take};

pub use framing::{request_from_line, response_from_line, Request, Response};
pub use layout::{ensure_data_dir, Layout};

use std::path::Path;
use std::path::PathBuf;

/// The channel's socket file name inside the data dir (the p4 name —
/// `server.sock` doubles as the server's lock).
pub const SOCKET_NAME: &str = "server.sock";

/// The longest unix socket path this system binds, in bytes (the p4
/// measurement: 108 on Linux and Android, 103 elsewhere — `sun_path`).
/// Windows channels are named pipes whose name is a fixed-length hash of
/// the socket path, so the limit does not apply there.
#[cfg(unix)]
pub const MAX_SOCKET_PATH_BYTES: usize = if cfg!(any(target_os = "linux", target_os = "android")) {
    108
} else {
    103
};

/// The maximum length of a single request line (1 MiB). A peer that
/// streams bytes without `\n` past the cap gets a typed error answer and
/// its connection closed — unbounded line accumulation could OOM the
/// server (fix-round-1 #5). Both channel implementations enforce it.
pub const MAX_LINE_BYTES: usize = 1 << 20;

/// The channel's socket path: `<data-dir>/server.sock`.
pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SOCKET_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_is_the_p4_name() {
        assert_eq!(
            socket_path(Path::new("/data")),
            Path::new("/data/server.sock")
        );
        assert_eq!(SOCKET_NAME, "server.sock");
    }

    #[cfg(unix)]
    #[test]
    fn max_socket_path_bytes_matches_the_system() {
        // The p4 measurement, pinned per host OS.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert_eq!(MAX_SOCKET_PATH_BYTES, 108);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        assert_eq!(MAX_SOCKET_PATH_BYTES, 103);
    }

    #[test]
    fn ensure_data_dir_is_private_and_idempotent() {
        // The 0700 rule + the E7S6 refusals live in `layout` — pinned
        // there (`layout::tests::ensure_data_dir_is_private_and_idempotent`
        // + `layout::tests::check_own_place_refuses_home_and_root`);
        // this keeps the re-export's idempotence for the channel callers.
        let dir =
            std::env::temp_dir().join(format!("pi-rust-e7s1-datadir-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_data_dir(&dir).unwrap();
        ensure_data_dir(&dir).unwrap(); // idempotent
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "a dir pi-rust creates is 0700");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
