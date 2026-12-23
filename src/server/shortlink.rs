//! E7S6 — the socket short-path symlink (the p4 `local-socket.ts`
//! short-link mechanism, rust-native; POSIX ONLY — the Windows channel
//! is a named pipe whose name is a fixed-length hash of the socket
//! path, so the `sun_path` limit never applies there: the documented
//! no-op, `src/server/pipe.rs`).
//!
//! **Why:** a unix socket path is length-limited (~108 bytes on Linux,
//! ~103 elsewhere — [`MAX_SOCKET_PATH_BYTES`]), and the layout's data
//! dirs are long (Application Support paths are long — p4's words). A
//! data dir deeper than the limit cannot bind directly, so pi-rust
//! binds AND connects through a short link: a symbolic link to the
//! data dir, named by the first 16 hex digits of the SHA-256 of the
//! data dir's path, in a folder `pi-rust` of
//!
//! - macOS: the per-user temporary folder (`getconf DARWIN_USER_TEMP_DIR`
//!   — private to the user, emptied at boot, its daily cleanup never
//!   removes links);
//! - Linux and Android: `$XDG_RUNTIME_DIR` when it is an absolute path;
//!   without it a too-long path is refused (the typed error names the
//!   bytes, the limit and "use a shorter data dir" — p4's wording).
//!
//! **The mechanics (p4, verbatim shape):** the socket file STAYS in the
//! data dir (it is the lock; the link holds no state) — binding through
//! the link creates the socket file in the real 0700 dir (symlinks
//! resolve at the filesystem level), and any process of the user remakes
//! the link when missing or wrong. The link is made ATOMICALLY (a temp
//! name + rename — another process never sees it missing or half made)
//! in a folder created 0700, and the folder is trusted only when its
//! PARENT is private to the user and the folder is a user-owned
//! directory (p4's `checkPrivate` + the `lstat` uid checks — whoever
//! could swap the link could have the command trust a socket outside
//! the data dir; the link name is an unpredictable hash inside a
//! user-private folder, so the connect permission check against the
//! RESOLVED file + dir still holds).
//!
//! **Where it lives:** [`socket_address`] is the CLIENT-side bind/
//! connect resolver ([`exchange`] and
//! [`ChannelClient::connect`](crate::server::ChannelClient::connect)
//! connect through it); the TAKE uses [`bind_address`] — its temporary
//! name is longer than the socket's, so the take's fit decision carries
//! the temporary's budget too (p4's `checkSocketPaths` rule); the e2e
//! is `tests/e7s6_file_layout.rs` (a deep data dir → serve →
//! status/list connect through the link), the matrix
//! `docs/tests/e7s6-file-layout.md`.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sha2::Digest; // the repo's existing dep (the Windows pipe name hashes with it)
use std::os::unix::ffi::OsStrExt; // the hash input: the path's encoded bytes (no lossy hop)
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use crate::server::MAX_SOCKET_PATH_BYTES;

/// The address the socket file at `path` is bound and connected by:
/// `path` when it fits this system's socket paths, else the same name
/// through the short link to its directory ([`short_link_in`], created
/// or remade when missing or wrong). A too-long path WITHOUT a link
/// folder — or with one too deep for the LINKED SOCKET PATH through
/// it — fails with the typed error (p4's wording shape: the bytes,
/// the limit, "use a shorter data dir").
///
/// The CLIENT-side resolver (`exchange`/`ChannelClient::connect` —
/// the client binds nothing but the socket itself — so it prices the
/// linked socket path ALONE). The TAKE uses [`bind_address`]: its
/// temporary name is longer than the socket's, so the take's fit
/// decision carries the temporary's budget too (p4's `checkSocketPaths`
/// rule).
pub fn socket_address(path: &Path) -> Result<PathBuf> {
    socket_address_in(path, link_folder()?)
}

/// The TAKE's bind address (E7S6 — p4's `checkSocketPaths` decision,
/// "a take's temporary names included"): the socket path when BOTH it
/// and the take's longest temporary name (`.pi-tmp-<8 hex>-<name>` —
/// [`bind_temporary`](crate::server::channel)'s shape) fit this
/// system's socket paths directly; else the same name through the
/// short link — but only when the link folder's depth allows the
/// take's TEMPORARY through it too (a folder too deep for the linked
/// temporary is the typed refusal — bug-round-1 #6, scoped to the
/// take by bug-round-3: the client prices the linked socket alone,
/// it binds nothing but the socket). The socket file lands in the
/// real 0700 data dir either way — the link resolves at the
/// filesystem level.
pub fn bind_address(socket: &Path) -> Result<PathBuf> {
    bind_address_in(socket, link_folder()?)
}

/// [`bind_address`] with the link folder given (the testable core).
fn bind_address_in(socket: &Path, folder: Option<PathBuf>) -> Result<PathBuf> {
    let name = socket
        .file_name()
        .context("the socket path names no file")?;
    // The longest path the take binds: the directory + the temporary
    // name (`.pi-tmp-` 8 + 8 hex digits + the separator + the socket's
    // name — the take's budget, p4's rule's pi-rust shape: pi-rust's
    // temporary is LONGER than its only socket name, so unlike p4
    // (supervisor.sock outlives its 13-byte temporary) the decision
    // must price the temporary explicitly).
    let dir_len = socket.parent().map(|d| d.as_os_str().len()).unwrap_or(0);
    let longest = dir_len + 1 + 8 + 8 + 1 + name.len();
    if socket.as_os_str().len() <= MAX_SOCKET_PATH_BYTES && longest <= MAX_SOCKET_PATH_BYTES {
        return Ok(socket.to_path_buf());
    }
    // The take's budget through the link TOO (bug-round-1 #6, scoped
    // to the TAKE by bug-round-3 — the module doc): the linked
    // temporary (`.pi-tmp-<8 hex>-<name>` in `<folder>/<16 hex>/`)
    // sits 17 bytes longer than the linked socket, so it can overflow
    // even when the linked socket fits — and then the constraint is
    // the LINK FOLDER's depth, not the data dir's path (shortening
    // the data dir would not help — the linked lengths depend on the
    // folder). Refuse truthfully and EARLY (before any link is made).
    // The CLIENT resolver ([`socket_address_in`]) does NOT carry this
    // price — the client binds nothing but the socket.
    if let Some(folder) = folder.as_ref() {
        let linked_temporary_len = folder.as_os_str().len() + 1 + 16 + 1 + 17 + name.len();
        if linked_temporary_len > MAX_SOCKET_PATH_BYTES {
            bail!(
                "the socket path {} leaves no room for the take's temporary through the short \
                 link's folder {} — the temporary would need {linked_temporary_len} bytes, \
                 longer than the {MAX_SOCKET_PATH_BYTES} this system allows, and the folder is \
                 too deep for pi-rust's paths through it: the LINK FOLDER's depth is the \
                 constraint — a shorter data directory path does not shorten it; use a \
                 shallower link folder",
                socket.display(),
                folder.display(),
            );
        }
    }
    through_link(socket, folder)
}

/// [`socket_address`] with the link folder given (the testable core —
/// `None` = this system has no link folder).
fn socket_address_in(path: &Path, folder: Option<PathBuf>) -> Result<PathBuf> {
    if path.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
        return Ok(path.to_path_buf());
    }
    through_link(path, folder)
}

/// The same name through the short link to the path's directory (the
/// shared mechanics of the two resolvers): the link folder's absence
/// and a link folder too deep for the LINKED SOCKET PATH are the typed
/// refusals (p4's wording shape). The take's temporary budget through
/// the link is [`bind_address_in`]'s decision (bug-round-3: the client
/// binds nothing but the socket — it prices the linked socket alone;
/// the module doc).
fn through_link(path: &Path, folder: Option<PathBuf>) -> Result<PathBuf> {
    let dir = path
        .parent()
        .context("the socket path names no directory")?;
    let file = path.file_name().context("the socket path names no file")?;
    let Some(folder) = folder else {
        bail!(
            "the socket path {} is {} bytes, longer than the {MAX_SOCKET_PATH_BYTES} this \
             system allows, and this system has no folder for a short link to {} (macOS: the \
             per-user temporary folder; Linux: $XDG_RUNTIME_DIR must be an absolute path); use \
             a data directory with a shorter path",
            path.display(),
            path.as_os_str().len(),
            dir.display()
        );
    };
    // Price the LINKED SOCKET PATH (bug-round-3 — the client's budget,
    // and the take's floor): the linked socket is `<folder>/<16 hex>/
    // <name>`; a folder too deep for it has no viable link for EITHER
    // resolver. The take's temporary through the link (17 bytes longer
    // than the socket's name) is priced by [`bind_address_in`] BEFORE
    // this call — the client binds nothing but the socket (the module
    // doc), so the temporary's price is not the client's decision.
    let linked_socket_len = folder.as_os_str().len() + 1 + 16 + 1 + file.len();
    if linked_socket_len > MAX_SOCKET_PATH_BYTES {
        bail!(
            "the socket path {} is {} bytes, longer than the {MAX_SOCKET_PATH_BYTES} this \
             system allows, and the short link's folder {} is too deep for the linked socket \
             path through it ({linked_socket_len} bytes): the LINK FOLDER's depth is the \
             constraint — a shorter data directory path does not shorten it; use a shallower \
             link folder",
            path.display(),
            path.as_os_str().len(),
            folder.display(),
        );
    }
    let linked = short_link_in(&folder, dir)?.join(file);
    debug_assert!(
        linked.as_os_str().len() <= MAX_SOCKET_PATH_BYTES,
        "the early price IS the linked path's"
    );
    Ok(linked)
}

/// The folder of this system's short links, `pi-rust` in a folder
/// private to the user: on macOS the per-user temporary folder
/// (`getconf DARWIN_USER_TEMP_DIR`: emptied at boot, its daily cleanup
/// removes no links), elsewhere `$XDG_RUNTIME_DIR` when it is an
/// absolute path; else `None`.
#[cfg(target_os = "macos")]
fn link_folder() -> Result<Option<PathBuf>> {
    Ok(Some(darwin_user_temp()?.join(FAMILY)))
}

/// [`link_folder`] on Linux and every other POSIX system: the
/// `$XDG_RUNTIME_DIR` branch (macOS has its own above).
#[cfg(not(target_os = "macos"))]
fn link_folder() -> Result<Option<PathBuf>> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && !p.as_os_str().is_empty());
    Ok(runtime.map(|r| r.join(FAMILY)))
}

/// The link folder's name under the platform's private folder (the
/// pi-rust family — M-1, never squat p4's `pi`).
const FAMILY: &str = "pi-rust";

/// macOS's per-user temporary folder, private to the user whatever the
/// environment says: asked of `getconf` ONCE (a process value, not a
/// cache an owner could drop — a failure is kept, no fallback to
/// `TMPDIR`; p4's shape).
#[cfg(target_os = "macos")]
fn darwin_user_temp() -> Result<PathBuf> {
    static USER_TEMP: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let said = USER_TEMP.get_or_init(|| {
        let out = std::process::Command::new("/usr/bin/getconf")
            .arg("DARWIN_USER_TEMP_DIR")
            .output()
            .map_err(|e| format!("running getconf DARWIN_USER_TEMP_DIR: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "getconf DARWIN_USER_TEMP_DIR exited with {}",
                out.status
            ));
        }
        let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
        // A trust boundary: another program's output.
        if !said.starts_with('/') {
            return Err(format!("getconf DARWIN_USER_TEMP_DIR said {said:?}"));
        }
        Ok(PathBuf::from(said))
    });
    said.clone().map_err(|e| anyhow::anyhow!("{e}"))
}

/// The short link to the directory `dir` in the link folder `folder`,
/// made or set to point there when it is missing or points elsewhere:
/// `<folder>/<the first 16 hex digits of the SHA-256 of dir>`. The
/// folder is created 0700 (its parent must already be private to the
/// user — [`check_private`]); an existing folder must be a directory
/// of this user's (the `lstat` uid check — p4), and is tightened to
/// 0700 (the link folder is pi-rust's own runtime folder, not user
/// content — unlike the data dir, an existing one does NOT keep its
/// mode; p4's `shortLink` forces it).
fn short_link_in(folder: &Path, dir: &Path) -> Result<PathBuf> {
    // The folder's parent is the user's alone: a folder there that is
    // no directory of the user's was not made by pi-rust.
    let parent = folder.parent().context("the link folder names no parent")?;
    check_private(parent)?;
    // Created 0700; something else there by that name is refused below
    // (the lstat checks), not swallowed.
    match std::fs::create_dir(folder) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(e).with_context(|| format!("creating the link folder {}", folder.display()))
        }
    }
    // Its parent is the user's alone: the folder must be a directory of
    // this user's (lstat — a symlink or a file there was not made by
    // pi-rust), else refused.
    let uid = own_uid()?;
    let found = std::fs::symlink_metadata(folder)
        .with_context(|| format!("stating the link folder {}", folder.display()))?;
    if !found.is_dir() || found.uid() != uid {
        bail!(
            "{} is not a directory of this user's; remove it",
            folder.display()
        );
    }
    set_private(folder)?;
    let link = link_in(folder, dir);
    match std::fs::read_link(&link) {
        Ok(target) if target == dir => return Ok(link),
        // None there, or no link (EINVAL on Linux — a non-symlink file
        // at the name): replaced below (p4's ENOENT/EINVAL set).
        Ok(_) => {}
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.kind() == std::io::ErrorKind::InvalidInput => {}
        Err(e) => {
            return Err(e).with_context(|| format!("reading the short link {}", link.display()))
        }
    }
    // Made beside it, then renamed into place: another process never
    // sees the link missing or half made (p4's atomicity).
    let temporary = folder.join(format!(
        ".pi-link-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    std::os::unix::fs::symlink(dir, &temporary)
        .with_context(|| format!("making the short link {}", temporary.display()))?;
    std::fs::rename(&temporary, &link).with_context(|| {
        format!(
            "placing the short link {} (from {})",
            link.display(),
            temporary.display()
        )
    })?;
    Ok(link)
}

/// The link's name in the folder: the first 16 hex digits of the
/// SHA-256 of `dir`'s encoded path (p4's `linkIn` — the name is
/// unpredictable, so a squatter cannot pre-place a link at it).
fn link_in(folder: &Path, dir: &Path) -> PathBuf {
    let digest = sha2::Sha256::digest(dir.as_os_str().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    folder.join(&hex[..16])
}

/// Throws unless `dir` (through links — `metadata`, p4's `stat`) is a
/// directory of this user's that no other user may change: the
/// per-user temporary folder and `$XDG_RUNTIME_DIR` are 0700 by their
/// systems' rules; a variable may still name another.
fn check_private(dir: &Path) -> Result<()> {
    let md = std::fs::metadata(dir)
        .with_context(|| format!("stating the link folder's parent {}", dir.display()))?;
    let uid = own_uid()?;
    let mode = md.permissions().mode();
    if md.uid() != uid || (mode & 0o077) != 0 {
        bail!(
            "{} is not private to this user (mode {:o}); it can hold no short link",
            dir.display(),
            mode & 0o777
        );
    }
    Ok(())
}

/// The link folder's mode: 0700 (pi-rust's own runtime folder — the
/// data dir's "existing keeps its mode" rule does NOT apply here; p4's
/// `shortLink` forces it).
fn set_private(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("setting 0700 on the link folder {}", dir.display()))
}

/// This user's uid — WITHOUT a libc dep (the repo carries none: the
/// channel derives its errno facts from `io::Error` instead). A probe
/// file pi-rust itself creates in the temp dir answers it: the file's
/// owner IS this user by construction. Cached for the process (a uid
/// never changes mid-process).
fn own_uid() -> Result<u32> {
    static UID: OnceLock<Result<u32, String>> = OnceLock::new();
    let uid = UID.get_or_init(|| {
        use std::os::unix::fs::MetadataExt;
        let probe =
            std::env::temp_dir().join(format!(".pi-rust-uid-{}", uuid::Uuid::new_v4().simple()));
        let result = (|| -> Result<u32> {
            let _file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
                .with_context(|| format!("probing the uid via {}", probe.display()))?;
            let md = std::fs::metadata(&probe)
                .with_context(|| format!("stating the uid probe {}", probe.display()))?;
            Ok(md.uid())
        })();
        let _ = std::fs::remove_file(&probe);
        result.map_err(|e| format!("{e:#}"))
    });
    uid.clone().map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A PRIVATE runtime stand-in: a 0700 root (the link folder's
    /// parent must be private — the test's own /tmp is not, and must
    /// not be). The name is SHORT on purpose: the link path
    /// `<root>/pi-rust/<16 hex>/server.sock` must itself fit the
    /// system's socket limit (macOS: 103 bytes — the macOS runner's
    /// TMPDIR is already ~45, leaving little room).
    fn private_root(tag: &str) -> PathBuf {
        private_root_in(&std::env::temp_dir(), tag)
    }

    /// [`private_root`] under a SPECIFIC base — a path-length-budget
    /// test needs a base whose depth is KNOWN (bug-round-3): the
    /// macOS runner's `$TMPDIR` (`/var/folders/...`, ~47) is too deep
    /// for the linked-temporary window, while `/tmp` (resolving to
    /// `/private/tmp` on macOS) is shallow on every unix.
    fn private_root_in(base: &Path, tag: &str) -> PathBuf {
        let root = base.join(format!(
            "e7s6-{}-{}",
            tag,
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    /// The socket-path budget: a path over the limit for a SHORT data
    /// dir (the deep-dir case, without needing a deep temp tree).
    fn over_long(data_dir: &Path) -> PathBuf {
        // MAX_SOCKET_PATH_BYTES is 108 (linux) / 103 (macOS); pad the
        // dir well past both, staying under PATH_MAX.
        let pad = "deep".repeat((MAX_SOCKET_PATH_BYTES / 2) + 8);
        data_dir.join(pad)
    }

    #[test]
    fn socket_address_returns_a_fitting_path_unchanged() {
        let path = Path::new("/data/dir/server.sock");
        // Fits on every platform (≤ 103) — no folder needed, no link made.
        assert_eq!(socket_address_in(path, None).unwrap(), path);
        assert_eq!(
            socket_address_in(path, Some(Path::new("/unused").into())).unwrap(),
            path
        );
    }

    #[test]
    fn socket_address_resolves_an_over_long_path_through_the_link() {
        let root = private_root("rs");
        // The "real" data dir is the root itself; the DEEP path under
        // it is what exceeds the limit (it need not exist — the link
        // may point at a missing target; the socket file lands there
        // when the dir is made, the e2e's shape).
        let deep = over_long(&root);
        let socket = deep.join("server.sock");
        assert!(socket.as_os_str().len() > MAX_SOCKET_PATH_BYTES);
        let folder = root.join(FAMILY);
        let address = socket_address_in(&socket, Some(folder.clone())).unwrap();
        // The address lives in the link folder and carries the socket's name.
        assert_eq!(address.file_name().unwrap(), "server.sock");
        assert!(address.as_os_str().len() <= MAX_SOCKET_PATH_BYTES);
        // The link (the address's parent) is the hash-named symlink to
        // the deep dir; the folder is 0700.
        let link = address.parent().unwrap();
        assert_eq!(link.parent().unwrap(), folder.as_path());
        assert_eq!(link.file_name().unwrap().len(), 16);
        assert_eq!(std::fs::read_link(link).unwrap(), deep);
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // Idempotent: the second resolution returns the SAME link.
        let again = socket_address_in(&socket, Some(folder)).unwrap();
        assert_eq!(again, address);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn short_link_is_made_atomically_and_remade_when_wrong() {
        let root = private_root("at");
        let folder = root.join(FAMILY);
        let dir = root.join("target");
        std::fs::create_dir(&dir).unwrap();
        let link = short_link_in(&folder, &dir).unwrap();
        // The name is the hash shape (16 hex) and the target is dir.
        assert_eq!(link.parent().unwrap(), folder.as_path());
        assert_eq!(link.file_name().unwrap().len(), 16);
        assert_eq!(std::fs::read_link(&link).unwrap(), dir);
        // A WRONG link (pointing elsewhere) is remade (the replace
        // path: readlink says "elsewhere" → temp + rename over it).
        let other = root.join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let link2 = short_link_in(&folder, &dir).unwrap();
        assert_eq!(link2, link);
        assert_eq!(std::fs::read_link(&link).unwrap(), dir);
        // No temp names left behind (the atomic make cleans up).
        let leftovers: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().starts_with(".pi-link-"))
            .collect();
        assert!(leftovers.is_empty(), "temp links left: {leftovers:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_squatted_link_folder_or_public_parent_is_refused() {
        // A non-private parent (the link folder's parent must be
        // private to the user — p4's checkPrivate).
        let root = private_root("pb");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dir = root.join("target");
        std::fs::create_dir(&dir).unwrap();
        let err = short_link_in(&root.join(FAMILY), &dir).unwrap_err();
        assert!(
            format!("{err:#}").contains("not private to this user"),
            "the public-parent refusal: {err:#}"
        );
        // A FILE where the link folder belongs: not a directory of
        // this user's.
        let root2 = private_root("sq");
        let folder2 = root2.join(FAMILY);
        std::fs::write(&folder2, b"not a folder").unwrap();
        let err = short_link_in(&folder2, &dir).unwrap_err();
        assert!(
            format!("{err:#}").contains("not a directory of this user's"),
            "the squatted-folder refusal: {err:#}"
        );
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&root2).unwrap();
    }

    #[test]
    fn an_over_long_path_without_a_link_folder_is_the_typed_error() {
        // No folder (None) + over long → the p4 wording shape: the
        // bytes, the limit, "use a shorter data dir".
        let socket = Path::new("/data")
            .join("d".repeat(MAX_SOCKET_PATH_BYTES))
            .join("server.sock");
        assert!(socket.as_os_str().len() > MAX_SOCKET_PATH_BYTES);
        let err = socket_address_in(&socket, None).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("longer than the"), "{text}");
        assert!(text.contains("shorter path"), "{text}");
    }

    #[test]
    fn bind_address_prices_the_temporary_budget_too() {
        // The take's fit decision carries the temporary's budget
        // (p4's checkSocketPaths rule): a socket path that FITS on its
        // own but leaves no room for `.pi-tmp-<8 hex>-server.sock`
        // still takes the link — while the client resolver (the socket
        // fits) connects the real path directly (the same file).
        //
        // The SHALLOW base (bug-round-3 — macOS reachability): the
        // scenario needs the LINKED temporary to fit (folder + 46 ≤
        // MAX). Under the macOS runner's $TMPDIR (/var/folders/...,
        // ~47) the root is ~62, the folder ~70 and the linked
        // temporary ~116 > 103 — the take's CORRECT refusal (bug-
        // round-1 #6's price, scoped to the take) makes the scenario
        // unreachable on that runner. `/tmp` (→ /private/tmp on macOS)
        // keeps the same shape on every unix: root ~20 → folder 28 →
        // linked temporary 74 ≤ 103.
        let root = private_root_in(Path::new("/tmp"), "bud");
        let folder = root.join(FAMILY);
        // Land the data dir in the window: the socket path fits, the
        // temporary (18 bytes longer) does not — on every platform.
        let pad = "d".repeat(MAX_SOCKET_PATH_BYTES.saturating_sub(21 + root.as_os_str().len()));
        let data = root.join(pad);
        let socket = data.join("server.sock");
        assert!(
            socket.as_os_str().len() <= MAX_SOCKET_PATH_BYTES,
            "the setup"
        );
        assert!(
            socket.as_os_str().len() + 17 > MAX_SOCKET_PATH_BYTES,
            "the setup: the temporary must NOT fit directly"
        );
        // The take takes the link; the client connects the real path.
        let address = bind_address_in(&socket, Some(folder.clone())).unwrap();
        assert_ne!(address, socket, "the temporary budget forces the link");
        assert_eq!(address.file_name().unwrap(), "server.sock");
        assert_eq!(std::fs::read_link(address.parent().unwrap()).unwrap(), data);
        assert_eq!(socket_address_in(&socket, Some(folder)).unwrap(), socket);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_linked_temporary_is_priced_too() {
        // Bug-round-1 #6's window — bug-round-3 SCOPED it to the TAKE:
        // the link folder deep enough that the linked SOCKET fits but
        // the take's TEMPORARY (`.pi-tmp-<8 hex>-`, 17 bytes longer
        // than the socket's name) does not — `bind_address_in` must
        // refuse TRUTHFULLY (the link folder's depth is the constraint
        // — a shorter data dir would not help) and EARLY (before any
        // link is made). The CLIENT prices the linked socket ALONE (it
        // binds nothing but the socket — the module doc): at this same
        // folder its linked socket fits (exactly MAX) and it would
        // proceed to the link — pinned one byte deeper below, where
        // the linked socket is over too and `through_link` refuses.
        // The folders below do NOT exist: the refusals are the depth
        // ones, not filesystem errors (and the folders are NOT made —
        // the prices run first). The budget: folder_len = MAX - 29 →
        // the linked socket folder + 29 (exactly MAX — fits), the
        // linked temporary folder + 46 (over — refused).
        let folder = PathBuf::from(format!("/{}", "f".repeat(MAX_SOCKET_PATH_BYTES - 30)));
        assert_eq!(folder.as_os_str().len(), MAX_SOCKET_PATH_BYTES - 29);
        assert!(!folder.exists());
        let socket = Path::new("/data")
            .join("d".repeat(MAX_SOCKET_PATH_BYTES))
            .join("server.sock");
        assert!(socket.as_os_str().len() > MAX_SOCKET_PATH_BYTES);
        let text = format!(
            "{:#}",
            bind_address_in(&socket, Some(folder.clone())).unwrap_err()
        );
        assert!(
            text.contains("too deep") && text.contains("LINK FOLDER"),
            "the refusal names the link folder as the constraint: {text}"
        );
        // The early price made no filesystem trace.
        assert!(
            !folder.exists(),
            "the refusal runs before any folder is made"
        );
        // One byte deeper the LINKED SOCKET is over the limit too —
        // the client's own price (through_link) refuses it, and the
        // take still refuses (its temporary is 17 bytes longer still).
        let deeper = PathBuf::from(format!("/{}", "f".repeat(MAX_SOCKET_PATH_BYTES - 29)));
        assert_eq!(deeper.as_os_str().len(), MAX_SOCKET_PATH_BYTES - 28);
        assert!(!deeper.exists());
        for resolve in [
            bind_address_in(&socket, Some(deeper.clone())),
            socket_address_in(&socket, Some(deeper.clone())),
        ] {
            let text = format!("{:#}", resolve.unwrap_err());
            assert!(
                text.contains("too deep") && text.contains("LINK FOLDER"),
                "the refusal names the link folder as the constraint: {text}"
            );
        }
        assert!(
            !deeper.exists(),
            "the refusal runs before any folder is made"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_macos_link_folder_is_the_user_temp_family() {
        // macOS: DARWIN_USER_TEMP_DIR + the family (no env read).
        let folder = link_folder().unwrap().expect("macOS always has one");
        assert!(folder.ends_with(FAMILY), "{}", folder.display());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn the_posix_link_folder_follows_xdg_runtime_dir() {
        // Linux/Android: $XDG_RUNTIME_DIR when an absolute path moves
        // it, else None (the typed refusal's precondition) — the
        // result tracks the process env exactly.
        let folder = link_folder().unwrap();
        match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
            Some(r) if r.is_absolute() && !r.as_os_str().is_empty() => {
                assert_eq!(folder, Some(r.join(FAMILY)));
            }
            _ => assert!(
                folder.is_none(),
                "no absolute XDG_RUNTIME_DIR → no folder: {folder:?}"
            ),
        }
    }
}
