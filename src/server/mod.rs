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
//! **Data dir (PROVISIONAL until E7S6):** pi-rust's only home-dir runtime
//! convention is the agent dir (`~/.pi/agent`, `src/config.rs`
//! `resolve_agent_dir`) — config (settings/auth/models), not runtime
//! state, so it is NOT reused for the channel. Until E7S6 maps the real
//! p4-style layout, [`provisional_data_dir`] resolves a platform-
//! appropriate private dir: Linux `$XDG_CONFIG_HOME`/`~/.config/pi-rust`,
//! macOS `~/Library/Application Support/pi-rust`, Windows
//! `%LOCALAPPDATA%\pi-rust` (mirroring the p4 layout from the scoping
//! report, `docs/parity/2026-12-15-p4-scoping.md`).
//!
//! **Short-path caveat:** unix socket paths are length-limited (~108
//! bytes on Linux, ~103 elsewhere — [`MAX_SOCKET_PATH_BYTES`]); a data
//! dir deeper than that cannot bind. p4 fixes this with a symlink short
//! path in a user-private folder — that fix belongs to **E7S6**, not
//! here; a too-long path fails with a typed error naming the limit.
//!
//! **Out of this story (per the epic):** the server daemon (E7S2), the
//! supervisor (E7S3), forked workers (E7S4), the control CLI (E7S5), the
//! file layout (E7S6) and the session-store bridge (E7S7). No HTTP, no
//! token, no multi-user ACL (the Things-Layer is out of E7 entirely).
//!
//! **Where it lives:** the POSIX channel in [`channel`]
//! (`src/server/channel.rs`), the Windows pipe in [`framing`]'s sibling
//! `src/server/pipe.rs` (re-exported under the same names); the e2e is
//! `tests/e7s1_socket_channel.rs`, the matrix `docs/tests/e7s1-socket-channel.md`.

pub mod framing;

/// E7S4 — the worker-control IPC + the server-side worker registry
/// (D26a; D31/D32 open — assumed defaults (a)/(a)): the worker-control
/// message set riding this channel + the registry that spawns/tracks/
/// stops/cleans-up one worker per session. Pure logic (no channel dep)
/// — crate-private: the binary's `serve` daemon + the hidden `__worker`
/// mode ([`crate::worker`]) drive it; the e2e drives it through the
/// channel itself.
pub(crate) mod worker;

#[cfg(unix)]
mod channel;
#[cfg(unix)]
pub use channel::{exchange, ChannelClient, Exchange, LockPolicy, ServerChannel, Take};

#[cfg(windows)]
mod pipe;
#[cfg(windows)]
pub use pipe::{exchange, ChannelClient, Exchange, LockPolicy, ServerChannel, Take};

pub use framing::{request_from_line, response_from_line, Request, Response};

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// The channel's socket file name inside the data dir (the p4 name —
/// `server.sock` doubles as the server's lock).
pub const SOCKET_NAME: &str = "server.sock";

/// The provisional data dir's name under the platform config folder
/// (PROVISIONAL until E7S6 maps the real layout).
pub const DATA_DIR_NAME: &str = "pi-rust";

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

/// This user's home dir (`$HOME` / `%USERPROFILE%` — the same env the
/// agent-dir resolution reads, `src/config.rs`).
fn home_dir() -> Result<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var)
        .ok()
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .with_context(|| format!("resolving the home dir (${var} unset)"))
}

/// The provisional platform-appropriate data dir (see the module docs —
/// PROVISIONAL until E7S6): `<platform config folder>/pi-rust`.
pub fn provisional_data_dir() -> Result<PathBuf> {
    Ok(data_dir_from(
        &home_dir()?,
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute()),
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
    ))
}

/// The pure resolution behind [`provisional_data_dir`] (testable without
/// touching process env): Linux XDG (`$XDG_CONFIG_HOME` or `~/.config`),
/// macOS `~/Library/Application Support`, Windows `%LOCALAPPDATA%` (or
/// `~/AppData/Local`), each with [`DATA_DIR_NAME`] appended.
fn data_dir_from(
    home: &Path,
    xdg_config_home: Option<PathBuf>,
    local_appdata: Option<PathBuf>,
) -> PathBuf {
    let base = if cfg!(windows) {
        local_appdata.unwrap_or_else(|| home.join("AppData").join("Local"))
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        xdg_config_home.unwrap_or_else(|| home.join(".config"))
    };
    base.join(DATA_DIR_NAME)
}

/// Creates the data dir privately (0700 when pi-rust creates it — the
/// agent-dir rule, `src/config.rs` `ensure_agent_dir`: an existing dir
/// keeps its mode). Reused verbatim: one 0700 rule for every private dir
/// pi-rust makes.
pub fn ensure_data_dir(path: &Path) -> Result<()> {
    crate::config::ensure_agent_dir(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_from_is_host_branch_correct() {
        let home = Path::new("/home/u");
        // The host's branch decides the base; each branch's inputs are honored.
        if cfg!(windows) {
            assert_eq!(
                data_dir_from(
                    home,
                    None,
                    Some(Path::new(r"C:\Users\u\AppData\Local").into())
                ),
                Path::new(r"C:\Users\u\AppData\Local\pi-rust")
            );
            assert_eq!(
                data_dir_from(home, None, None),
                home.join("AppData").join("Local").join("pi-rust")
            );
        } else if cfg!(target_os = "macos") {
            assert_eq!(
                data_dir_from(home, None, None),
                home.join("Library")
                    .join("Application Support")
                    .join("pi-rust")
            );
        } else {
            assert_eq!(
                data_dir_from(home, Some(Path::new("/xdg/cfg").into()), None),
                Path::new("/xdg/cfg/pi-rust")
            );
            assert_eq!(
                data_dir_from(home, None, None),
                home.join(".config").join("pi-rust")
            );
        }
    }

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
