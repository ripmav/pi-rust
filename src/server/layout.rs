//! E7S6 — the canonical file layout: the p4 config/data/state/cache
//! mapping for pi-rust (the p4 `packages/env/docs/paths.md` — "the one
//! statement of the layout" — mapped to pi-rust paths; ADR 0008, Epic
//! E7 in `docs/epics.md`). This replaces the PROVISIONAL data-dir
//! resolution E7S1 carried (`provisional_data_dir`, the platform CONFIG
//! folder) with the real layout; the provisional dir never shipped
//! (v1.6.0 predates E7S1) and is orphaned — no auto-migration (M-5).
//!
//! **The mapping (the design decision — implement, do not re-decide):**
//! pi-rust is its OWN tool: the family folder is **`pi-rust`** (never
//! squats p4's `Pi`/`pi` family — M-1). pi-rust's existing path
//! conventions win where they exist — the story is the layout "mapped
//! to pi-rust paths".
//!
//! | kind   | macOS                               | Linux                                | Windows                                    |
//! |--------|-------------------------------------|--------------------------------------|--------------------------------------------|
//! | config | `~/.pi/agent` (the agent dir — upstream compat, UNCHANGED) | same | same |
//! | data   | `~/Library/Application Support/pi-rust` | `$XDG_DATA_HOME/pi-rust` (default `~/.local/share/pi-rust`) | `%LOCALAPPDATA%\pi-rust` (default `<home>\AppData\Local\pi-rust`) |
//! | state  | `~/Library/Logs/pi-rust`            | `$XDG_STATE_HOME/pi-rust` (default `~/.local/state/pi-rust`) | `%LOCALAPPDATA%\pi-rust\logs` |
//! | cache  | `~/Library/Caches/pi-rust`          | `$XDG_CACHE_HOME/pi-rust` (default `~/.cache/pi-rust`) | `%LOCALAPPDATA%\pi-rust\cache` |
//!
//! - **Config IS the agent dir** (`~/.pi/agent`, `PI_CODING_AGENT_DIR` —
//!   `src/config.rs` `resolve_agent_dir`): settings/auth/models/mcp and
//!   the session store live there and are NOT moved (M-2 — the p4
//!   divergence: p4 puts the store in the data kind; pi-rust's store is
//!   the upstream-compat agent dir, `<agent-dir>/sessions`, D26b —
//!   documented in `docs/tests/e7s6-file-layout.md`).
//! - **The variables (p4's semantics):** on Linux and every other POSIX
//!   system but macOS each `XDG_*_HOME` that is an ABSOLUTE path moves
//!   its kind; unset, empty or relative → the default. macOS reads NO
//!   variable (an app started from Finder does not see a shell's
//!   variables — GUI and Terminal must find one place). Windows:
//!   `LOCALAPPDATA` counts (same absolute-moves semantics; default
//!   `<home>\AppData\Local`).
//! - **Override precedence:** `--data-dir` (and the agent/session-dir
//!   flags) win over the env vars over the canonical resolution —
//!   [`data_dir_for`] is the flag-vs-resolution helper the CLIs share.
//!   `--data-dir` overrides the DATA kind alone (state/cache stay
//!   canonical — nothing creates or reads them there; pi-rust has no
//!   p4 `--dir`-style all-kinds-in-one-folder mode).
//! - **The lean rule (M-3):** the resolver DEFINES all four roots (pure,
//!   testable, reported by `pi-rust paths`); pi-rust CREATES only
//!   config (the agent dir — `config::ensure_agent_dir`) + data
//!   ([`ensure_data_dir`]). State/cache are mapped + reported, NOT
//!   created — nothing writes there yet (the server log is a separate
//!   feature, out of E7).
//!
//! **Privacy (the 0700 rule, extended to every new dir):** every dir
//! pi-rust CREATES is 0700 — the agent dir and the data dir via
//! [`ensure_data_dir`] (an EXISTING dir keeps its mode), the socket
//! short link's folder via [`crate::server::shortlink`] (0700 when
//! made). p4's data-dir refusals land where cheap: the data dir must
//! not be the HOME dir or a FILESYSTEM ROOT (p4 `files.ts`
//! `checkOwnPlace` — a Pi's directory is pi-rust's own; [`ensure_data_dir`]).
//!
//! **Where it lives:** the pure resolver ([`layout_from`] — host branch
//! via `cfg!`, no process env touched) + the env wrappers ([`resolve`],
//! [`data_dir`]); the e2e is `tests/e7s6_file_layout.rs`, the matrix
//! `docs/tests/e7s6-file-layout.md`.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// The family folder name under every platform's roots (M-1 — pi-rust
/// is its own tool; never squat p4's `Pi`/`pi` family). Lower case on
/// every system (the p4 names rule).
pub const FAMILY_DIR: &str = "pi-rust";

/// The four file-kind roots for this user (the layout table above).
/// `config` is the agent dir — the caller's resolved one (M-2), not
/// re-derived here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The config kind: the agent dir (`~/.pi/agent` / `PI_CODING_AGENT_DIR`
    /// — `src/config.rs`), UNCHANGED by E7S6; the session store
    /// `<config>/sessions` lives under it (D26b — the p4 divergence).
    pub config: PathBuf,
    /// The data kind: `server.sock`, `supervisor.pid`, `stop.request`,
    /// the server state. Created privately (0700) on first use.
    pub data: PathBuf,
    /// The state kind (logs): mapped + reported, NOT created (M-3).
    /// `None` when home cannot be resolved (a HOME-less `--data-dir`
    /// run — the kind has no default without a home; the reporters
    /// render it null/`-`, nothing is created or read there).
    pub state: Option<PathBuf>,
    /// The cache kind: mapped + reported, NOT created (M-3).
    /// `None` under the same degradation as [`Layout::state`].
    pub cache: Option<PathBuf>,
}

/// The process-env inputs the pure resolver reads (kept as RAW values —
/// the absolute-path semantics live in [`layout_from`], so the
/// semantics are testable without touching process env).
#[derive(Debug, Default, Clone)]
pub struct PlatformEnv {
    /// `$XDG_DATA_HOME` (POSIX, not macOS).
    pub xdg_data_home: Option<PathBuf>,
    /// `$XDG_STATE_HOME` (POSIX, not macOS).
    pub xdg_state_home: Option<PathBuf>,
    /// `$XDG_CACHE_HOME` (POSIX, not macOS).
    pub xdg_cache_home: Option<PathBuf>,
    /// `%LOCALAPPDATA%` (Windows).
    pub local_appdata: Option<PathBuf>,
}

impl PlatformEnv {
    /// The inputs as the process env carries them (raw — the filtering
    /// is [`layout_from`]'s).
    pub fn from_process() -> Self {
        PlatformEnv {
            xdg_data_home: std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
            xdg_state_home: std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            xdg_cache_home: std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
            local_appdata: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        }
    }
}

/// The pure resolution (testable without touching process env): the
/// data/state/cache roots per the mapping table's HOST branch — Windows
/// `%LOCALAPPDATA%` (default `<home>\AppData\Local`; state/cache below
/// it), macOS `~/Library/{Application Support,Logs,Caches}` (reads NO
/// variable), other POSIX the XDG base dirs (each absolute var moves
/// its kind; unset/empty/relative → default). `config` is the given
/// agent dir (M-2 — never derived).
pub fn layout_from(home: &Path, agent_dir: &Path, env: &PlatformEnv) -> Layout {
    let (data, state, cache) = roots_from(home, env);
    Layout {
        config: agent_dir.to_path_buf(),
        data,
        state: Some(state),
        cache: Some(cache),
    }
}

/// The pure data/state/cache roots (the mapping table's host branch);
/// the XDG/LOCALAPPDATA semantics: an ABSOLUTE, non-empty value moves
/// its kind, anything else (unset/empty/relative) takes the default.
fn roots_from(home: &Path, env: &PlatformEnv) -> (PathBuf, PathBuf, PathBuf) {
    if cfg!(windows) {
        // Windows: LOCALAPPDATA counts (paths.md); state/cache live
        // BELOW the data root (`logs`/`cache` — the p4 Windows shape,
        // mapped to the pi-rust family folder).
        let base = absolute(env.local_appdata.as_deref())
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        let data = base.join(FAMILY_DIR);
        return (data.clone(), data.join("logs"), data.join("cache"));
    }
    if cfg!(target_os = "macos") {
        // macOS reads NO variable (p4's rule — Finder-launched apps do
        // not see a shell's variables; one place for GUI + Terminal).
        let lib = home.join("Library");
        return (
            lib.join("Application Support").join(FAMILY_DIR),
            lib.join("Logs").join(FAMILY_DIR),
            lib.join("Caches").join(FAMILY_DIR),
        );
    }
    // Linux and every other POSIX system: the XDG base dirs, each
    // movable by its absolute variable.
    (
        absolute(env.xdg_data_home.as_deref())
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join(FAMILY_DIR),
        absolute(env.xdg_state_home.as_deref())
            .unwrap_or_else(|| home.join(".local").join("state"))
            .join(FAMILY_DIR),
        absolute(env.xdg_cache_home.as_deref())
            .unwrap_or_else(|| home.join(".cache"))
            .join(FAMILY_DIR),
    )
}

/// An env value that MOVES a kind: absolute and non-empty (the p4
/// paths.md semantics — unset/empty/relative read as absent).
fn absolute(value: Option<&Path>) -> Option<PathBuf> {
    value
        .filter(|p| p.is_absolute() && !p.as_os_str().is_empty())
        .map(PathBuf::from)
}

/// This user's home dir (`$HOME` / `%USERPROFILE%` — the same env the
/// agent-dir resolution reads, `src/config.rs`).
pub fn home_dir() -> Result<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var)
        .ok()
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .with_context(|| format!("resolving the home dir (${var} unset)"))
}

/// The full layout for the agent dir `agent_dir` (the caller's resolved
/// one — M-2): home + process env + [`layout_from`].
pub fn resolve(agent_dir: &Path) -> Result<Layout> {
    Ok(layout_from(
        &home_dir()?,
        agent_dir,
        &PlatformEnv::from_process(),
    ))
}

/// The canonical DATA dir (the clients' resolution — `status`/`list`/
/// `paths`/`stop`/`supervise` need the data kind alone; the layout's
/// other kinds are the daemon's reporting concern).
pub fn data_dir() -> Result<PathBuf> {
    Ok(roots_from(&home_dir()?, &PlatformEnv::from_process()).0)
}

/// The data dir with the override precedence the CLIs share: the
/// `--data-dir` flag WINS, else the canonical resolution
/// (env > defaults — inside [`data_dir`]).
pub fn data_dir_for(flag: Option<PathBuf>) -> Result<PathBuf> {
    match flag {
        Some(d) => Ok(d),
        None => data_dir(),
    }
}

/// Creates the data dir privately (0700 when pi-rust creates it — the
/// agent-dir rule, `src/config.rs` `ensure_agent_dir`: an existing dir
/// keeps its mode) and refuses a dir that is NOT pi-rust's own place:
/// the HOME dir or a FILESYSTEM ROOT (p4 `files.ts` `checkOwnPlace` —
/// E7S6; the check runs on the REAL path, so a symlink to home is
/// refused too).
///
/// The refusal runs BEFORE the create (bug-round-2 — windows L-04, CI
/// run 51426783734): `ensure_agent_dir`'s `create_dir` on a WINDOWS
/// drive root (`C:\`) fails with ACCESS_DENIED (os error 5 — the caller
/// may not modify the drive root) instead of AlreadyExists, so an
/// ensure-FIRST order died on the permission operation (`creating agent
/// dir C:\: Access is denied`) before the typed refusal could fire —
/// POSIX reaches the refusal either way (`mkdir("/")` → EEXIST). The
/// check is best-effort on a NOT-yet-existing dir ([`check_own_place`]),
/// so the first-run create is unchanged and the 0700 rule still applies
/// when the dir is created.
pub fn ensure_data_dir(path: &Path) -> Result<()> {
    // The home check is skipped (not failed) when `$HOME` cannot be
    // read: a `--data-dir` run under a HOME-less environment still gets
    // the root refusal.
    check_own_place(path, home_dir().ok().as_deref())?;
    crate::config::ensure_agent_dir(path)?;
    Ok(())
}

/// p4's `checkOwnPlace`: the data dir must be a directory of pi-rust's
/// own — not the home dir, not a filesystem's root (the PURE form —
/// the home is given, so the refusals are testable without touching
/// process env).
///
/// BEST-EFFORT on a path that does not exist YET (bug-round-2): the
/// first-run data dir is not created when the check runs, and its
/// canonicalize fails with NotFound — such a path is neither the home
/// dir nor a filesystem root (both exist), so the check passes and the
/// caller's ensure creates it (0700). Any OTHER canonicalize failure
/// (an unresolvable component) still propagates with its context.
fn check_own_place(path: &Path, home: Option<&Path>) -> Result<()> {
    let real = match path.canonicalize() {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| {
                format!("resolving the real path of the data dir {}", path.display())
            });
        }
    };
    if let Some(home) = home {
        if let Ok(real_home) = home.canonicalize() {
            if real == real_home {
                bail!(
                    "the data dir {} is the home dir — pi-rust's data dir must be a directory \
                     of pi-rust's own",
                    path.display()
                );
            }
        }
    }
    // The root check holds on the canonicalized form on EVERY platform:
    // `parent()` is None when the LAST component is a root (std's rule,
    // `Path::parent`), which covers POSIX `/` and the WINDOWS verbatim
    // root `\\?\C:\` (canonicalize's shape for `C:\`) alike.
    if real.parent().is_none() {
        bail!(
            "the data dir {} is a filesystem root — pi-rust's data dir must be a directory of \
             pi-rust's own",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The XDG/LOCALAPPDATA semantics (p4 paths.md): an ABSOLUTE,
    /// non-empty value moves its kind; unset/empty/relative → the
    /// default. Tested through the pure resolver (no process env).
    #[test]
    fn roots_follow_the_host_branch_and_the_xdg_semantics() {
        let home = Path::new("/home/u");
        if cfg!(windows) {
            // LOCALAPPDATA absolute moves the base; state/cache below it.
            let env = PlatformEnv {
                local_appdata: Some(Path::new(r"C:\Users\u\AppData\Local").into()),
                ..Default::default()
            };
            let (data, state, cache) = roots_from(home, &env);
            assert_eq!(data, Path::new(r"C:\Users\u\AppData\Local\pi-rust"));
            assert_eq!(state, data.join("logs"));
            assert_eq!(cache, data.join("cache"));
            // Unset → the default base; a RELATIVE var reads as absent.
            let (data, _, _) = roots_from(home, &PlatformEnv::default());
            assert_eq!(data, home.join("AppData").join("Local").join("pi-rust"));
            let env = PlatformEnv {
                local_appdata: Some(Path::new(r"rel\local").into()),
                ..Default::default()
            };
            let (data, _, _) = roots_from(home, &env);
            assert_eq!(data, home.join("AppData").join("Local").join("pi-rust"));
        } else if cfg!(target_os = "macos") {
            // macOS reads NO variable: the Library folders, whatever
            // the env says.
            let env = PlatformEnv {
                xdg_data_home: Some(Path::new("/xdg/data").into()),
                xdg_state_home: Some(Path::new("/xdg/state").into()),
                xdg_cache_home: Some(Path::new("/xdg/cache").into()),
                local_appdata: None,
            };
            let (data, state, cache) = roots_from(home, &env);
            let lib = home.join("Library");
            assert_eq!(data, lib.join("Application Support").join("pi-rust"));
            assert_eq!(state, lib.join("Logs").join("pi-rust"));
            assert_eq!(cache, lib.join("Caches").join("pi-rust"));
        } else {
            // Linux and every other POSIX system: the XDG base dirs.
            let (data, state, cache) = roots_from(home, &PlatformEnv::default());
            assert_eq!(data, home.join(".local").join("share").join("pi-rust"));
            assert_eq!(state, home.join(".local").join("state").join("pi-rust"));
            assert_eq!(cache, home.join(".cache").join("pi-rust"));
            // An absolute var MOVES its kind (alone — the others keep
            // their defaults).
            let env = PlatformEnv {
                xdg_state_home: Some(Path::new("/xdg/state").into()),
                ..Default::default()
            };
            let (data, state, cache) = roots_from(home, &env);
            assert_eq!(data, home.join(".local").join("share").join("pi-rust"));
            assert_eq!(state, Path::new("/xdg/state/pi-rust"));
            assert_eq!(cache, home.join(".cache").join("pi-rust"));
            // Empty and relative read as absent (the default).
            for bad in [
                Some(Path::new("").into()),
                Some(Path::new("rel/state").into()),
            ] {
                let env = PlatformEnv {
                    xdg_state_home: bad,
                    ..Default::default()
                };
                let (_, state, _) = roots_from(home, &env);
                assert_eq!(state, home.join(".local").join("state").join("pi-rust"));
            }
        }
    }

    #[test]
    fn layout_from_carries_the_agent_dir_as_config() {
        // M-2: config IS the agent dir — the resolver never derives it.
        let agent = Path::new("/home/u/.pi/agent");
        let layout = layout_from(Path::new("/home/u"), agent, &PlatformEnv::default());
        assert_eq!(layout.config, agent);
        // The data kind is the platform data root + the family folder.
        if cfg!(target_os = "macos") {
            assert_eq!(
                layout.data,
                Path::new("/home/u/Library/Application Support/pi-rust")
            );
        } else if !cfg!(windows) {
            assert_eq!(layout.data, Path::new("/home/u/.local/share/pi-rust"));
        }
    }

    #[test]
    fn data_dir_for_gives_the_flag_the_precedence() {
        // --data-dir WINS (the override precedence, Scope 1).
        assert_eq!(
            data_dir_for(Some(PathBuf::from("/flag/dir"))).unwrap(),
            PathBuf::from("/flag/dir")
        );
        // No flag → the canonical resolution (the test process's HOME
        // decides; a parallel env-mutating test may unset HOME
        // mid-run — the resolution then errors, which is also correct
        // behavior; the shape is pinned when HOME is there). The exact
        // roots are layout_from's, tested above.
        if let Ok(resolved) = data_dir_for(None) {
            assert!(
                resolved.ends_with(FAMILY_DIR),
                "the canonical data dir ends with the family folder: {}",
                resolved.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_data_dir_is_private_and_idempotent() {
        use std::os::unix::fs::PermissionsExt;
        // The 0700 rule (the data dir's — the refusals are
        // `check_own_place`'s, tested below without process env).
        let dir =
            std::env::temp_dir().join(format!("pi-rust-e7s6-layout-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_data_dir(&dir).unwrap();
        ensure_data_dir(&dir).unwrap(); // idempotent
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "a dir pi-rust creates is 0700");
        // An existing dir keeps its mode (the rule's other half).
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_data_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "an existing dir keeps its mode");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn check_own_place_refuses_home_and_root() {
        // p4's checkOwnPlace refusals (the PURE form — no process env):
        // the home dir and a filesystem root are not pi-rust's own
        // place; a normal dir passes; an unset home skips the home
        // check (the root check stays).
        let root = std::env::temp_dir().join(format!("pi-rust-e7s6-own-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();
        let err = check_own_place(&home, Some(&home)).unwrap_err();
        assert!(
            format!("{err:#}").contains("must be a directory"),
            "the home refusal: {err:#}"
        );
        let err = check_own_place(Path::new("/"), None).unwrap_err();
        assert!(
            format!("{err:#}").contains("filesystem root"),
            "the root refusal: {err:#}"
        );
        let data = root.join("data");
        std::fs::create_dir(&data).unwrap();
        check_own_place(&data, Some(&home)).unwrap();
        check_own_place(&data, None).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn check_own_place_skips_a_not_yet_existing_dir() {
        // The best-effort half (bug-round-2): the first-run data dir
        // does not exist yet when the refusal check runs — such a path
        // is neither the home dir nor a filesystem root (both exist),
        // so the check PASSES and the caller's ensure creates it (the
        // 0700 rule applies on the create — pinned in
        // `ensure_data_dir_is_private_and_idempotent`, whose first call
        // now takes this very path). An ensure-first-then-check order
        // would have refused a missing path with the canonicalize
        // error instead — the first-run create would break.
        let root =
            std::env::temp_dir().join(format!("pi-rust-e7s6-own-missing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();
        let missing = root.join("not-yet-created");
        check_own_place(&missing, Some(&home)).unwrap();
        check_own_place(&missing, None).unwrap();
        // The create still works after the skip (the full first-run flow).
        ensure_data_dir(&missing).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_drive_root_refusal_fires_before_the_create_on_windows() {
        // bug-round-2's windows gate (CI run 51426783734, L-04): the
        // ensure-first order died on `create_dir("C:\")` → ACCESS_DENIED
        // (os error 5 — not AlreadyExists), so the typed refusal never
        // fired. `C:\` canonicalizes to the verbatim root `\\?\C:\`
        // (last component a root → `parent()` None), so the refusal
        // fires — from `check_own_place` AND from `ensure_data_dir`
        // itself (the refusal-before-the-create order, the regression
        // pin for the fix).
        let err = check_own_place(Path::new(r"C:\"), None).unwrap_err();
        assert!(
            format!("{err:#}").contains("filesystem root"),
            "the root refusal: {err:#}"
        );
        let err = ensure_data_dir(Path::new(r"C:\")).unwrap_err();
        assert!(
            format!("{err:#}").contains("filesystem root"),
            "the ensure-level refusal (before any create): {err:#}"
        );
    }
}
