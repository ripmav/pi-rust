//! WP-1208: core-owned extension discovery + classification
//! ([ADR 0004](../docs/adr/0004-rust-extensions-share-discovery-and-trust.md)).
//!
//! The core scans the SAME three locations the sidecar's original loader
//! used, in the same order, and CLASSIFIES each candidate:
//! - a directory carrying a `pi-ext.toml` manifest → **Rust peer** (spawned
//!   by the core, [ADR 0001](../docs/adr/0001-rust-extensions-as-bridge-subprocesses.md));
//! - TS shapes (a `.ts`/`.js` file, or a directory with a `package.json`
//!   `pi.extensions` manifest / `index.ts` / `index.js`) → **sidecar list**
//!   (sent to the sidecar as an explicit v7 `init.extensions`).
//!
//! Scan order (upstream `discoverAndLoadExtensions`): `<cwd>/.pi/extensions`
//! (project scope) → `<agentDir>/extensions` (agent scope) → each
//! `--extension-dir` in given order (CLI scope). Within a directory the
//! entries are walked alphabetically. Paths are deduped by their lexical
//! absolute form (upstream `path.resolve` semantics — not symlinks).
//!
//! Trust ([ADR 0004]: the gate is reused, not forked):
//! - **Rust** project-scope extensions (under `<cwd>/.pi/extensions`) are
//!   **inert unless the project is trusted** — skipped here, with a
//!   diagnostic, so they are never spawned (zero effect). Agent- and
//!   CLI-scope Rust extensions always load.
//! - **TS** extensions are passed to the sidecar in full (project scope
//!   included); the sidecar's existing `projectTrusted` gate excludes
//!   project-scope ones when untrusted (unchanged — the loaded set is
//!   identical to the pre-WP-1208 own-discovery behavior).
//!
//! The on-disk marker for the Rust kind is a **`pi-ext.toml`** in the
//! extension's directory (architecture doc, E1S1) — a directory with the
//! manifest is a Rust extension even if it also has an `index.ts`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// The current compilation target triple — the key the `[bin]` table is
/// indexed by (e.g. `aarch64-unknown-linux-gnu`). build.rs exports cargo's
/// `TARGET` as a compile-time env (rustc itself does not see `TARGET`).
const TARGET: &str = env!("PI_RUST_TARGET_TRIPLE");

/// The manifest file that marks a directory as a Rust extension.
pub const MANIFEST_FILE: &str = "pi-ext.toml";

/// A `bin` value: either one path for every target, or a table keyed by
/// target triple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinSpec {
    /// `bin = "path"` — the same executable for all targets.
    Single(String),
    /// `[bin]` table keyed by target triple.
    Triple(BTreeMap<String, String>),
}

/// A parsed `pi-ext.toml` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub name: String,
    pub description: Option<String>,
    pub bin: BinSpec,
}

impl Manifest {
    /// Resolve the `bin` value to a path. A relative `bin` is relative to
    /// the extension's directory (`dir.join`); an absolute `bin` is used
    /// as-is. The windows `.exe` fallback for that path happens in
    /// discovery (`resolve_executable` — cargo on windows emits
    /// `<name>.exe`, while the manifest keeps the bare name).
    /// `None` when a `[bin]` table has no entry for the current target.
    pub fn resolve_bin(&self, dir: &Path) -> Option<PathBuf> {
        let rel = match &self.bin {
            BinSpec::Single(s) => Some(s.clone()),
            BinSpec::Triple(m) => m.get(TARGET).cloned(),
        }?;
        Some(dir.join(&rel))
    }
}

/// The executable to spawn for a resolved `bin`: the bare path first,
/// then — when `windows_exe` is set (the windows suffix: `cargo build`
/// emits `<name>.exe` there, while the manifest keeps the bare name) —
/// the `.exe`-suffixed variant. When nothing exists the bare path is
/// returned so the caller's "bin missing" diagnostic names the manifest
/// value. (WP-1217 bug fix: without this, a scaffolded — or any
/// same-host-built — extension is dead on windows.)
fn resolve_executable(bin: &Path, windows_exe: bool) -> PathBuf {
    if bin.exists() {
        return bin.to_path_buf();
    }
    if windows_exe {
        let mut exe = bin.as_os_str().to_os_string();
        exe.push(".exe");
        let exe = PathBuf::from(exe);
        if exe.exists() {
            return exe;
        }
    }
    bin.to_path_buf()
}

/// Parse a `pi-ext.toml` manifest (a small, self-contained TOML subset:
/// top-level `key = "basic string"` pairs plus an optional `[bin]` table of
/// the same shape). No external dependency — the manifest is deliberately
/// simple (ADR 0004: the marker, not a config system).
pub fn parse_manifest(raw: &str) -> Result<Manifest, String> {
    // A UTF-8 BOM is not valid TOML content, but stripping it (as
    // `read_pi_extensions` does for `package.json`) keeps a BOM-prefixed
    // manifest from erroring as an invisible `unknown key '﻿name'`.
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut name: Option<String> = None;
    let mut in_bin_table = false;
    let mut description: Option<String> = None;
    let mut bin_single: Option<String> = None;
    let mut bin_table: Option<BTreeMap<String, String>> = None;
    let mut section: Option<String> = None;

    for (idx, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let lineno = idx + 1;
        if line.starts_with('[') {
            if !line.ends_with(']') || line.len() < 2 {
                return Err(format!("line {lineno}: malformed section header"));
            }
            let sect = line[1..line.len() - 1].trim().to_string();
            in_bin_table = in_bin_table || sect == "bin";
            section = Some(sect);
            continue;
        }
        let Some(eq) = line.find('=') else {
            return Err(format!("line {lineno}: expected `key = value`"));
        };
        let key = line[..eq].trim();
        // Quoted keys are legal TOML (target-triple keys): unquote them
        // (a bare key passes through unchanged).
        let key = if key.starts_with('"') && key.ends_with('"') && key.len() >= 2 {
            parse_basic_string(key).unwrap_or_else(|_| key.to_string())
        } else {
            key.to_string()
        };
        let value = parse_basic_string(line[eq + 1..].trim())?;
        match section.as_deref() {
            None => match key.as_str() {
                "name" => name = Some(value),
                "description" => description = Some(value),
                "bin" => bin_single = Some(value),
                other => return Err(format!("line {lineno}: unknown key '{other}'")),
            },
            Some("bin") => {
                if bin_single.is_some() {
                    return Err(format!("line {lineno}: `bin` is both a string and a table"));
                }
                if key.is_empty() {
                    return Err(format!("line {lineno}: empty key in [bin]"));
                }
                bin_table
                    .get_or_insert_with(BTreeMap::new)
                    .insert(key, value);
            }
            Some(other) => return Err(format!("line {lineno}: unknown section '{other}'")),
        }
    }

    let name = name.ok_or_else(|| "missing required key `name`".to_string())?;
    let bin = match (bin_single, bin_table) {
        (Some(s), None) => BinSpec::Single(s),
        (None, Some(t)) if !t.is_empty() => BinSpec::Triple(t),
        (None, None) if in_bin_table => {
            // The `[bin]` header was seen but carried no entries: name the
            // empty section instead of claiming `bin` is missing.
            return Err(
                "`bin` table is empty (expected at least one target-triple key)".to_string(),
            );
        }
        (None, None) => return Err("missing required key `bin`".to_string()),
        (None, Some(_)) => {
            return Err(
                "`bin` table is empty (expected at least one target-triple key)".to_string(),
            )
        }
        (Some(_), Some(_)) => return Err("`bin` is both a string and a table".to_string()),
    };
    Ok(Manifest {
        name,
        description,
        bin,
    })
}

/// Parse one TOML basic string (the surrounding quotes are included).
fn parse_basic_string(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    if b.len() < 2 || b[0] != b'"' || b[b.len() - 1] != b'"' {
        return Err(format!("expected a basic (double-quoted) string, got {s}"));
    }
    let inner = &s[1..s.len() - 1];
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            // TOML basic strings: a raw control char is an error, except a
            // raw tab, which is legal; the `\\t` escape is unaffected.
            if (c < '\u{20}' && c != '\t') || c == '\u{7f}' {
                return Err(format!("raw control char {c:?} in string"));
            }
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                if hex.len() != 4 {
                    return Err(format!("bad \\u escape: {hex}"));
                }
                let cp =
                    u32::from_str_radix(&hex, 16).map_err(|_| format!("bad \\u escape: {hex}"))?;
                out.push(char::from_u32(cp).ok_or_else(|| format!("bad \\u escape: {hex}"))?);
            }
            Some(other) => return Err(format!("unsupported escape \\{other}")),
            None => return Err("trailing backslash in string".to_string()),
        }
    }
    Ok(out)
}

/// One Rust extension to spawn: its directory, the parsed manifest and the
/// resolved, existence-checked, executable-checked `bin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustPeer {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub bin: PathBuf,
}

/// The result of a discovery pass.
#[derive(Debug)]
pub struct Discovery {
    /// The explicit TS entry paths (absolute) for the sidecar's v7
    /// `init.extensions`. Project scope is INCLUDED — the sidecar's
    /// `projectTrusted` gate filters it (unchanged behavior).
    pub ts: Vec<PathBuf>,
    /// The Rust peers to spawn (trust-gated: project scope excluded when
    /// untrusted; every entry has a resolvable, existing, executable `bin`).
    pub rust: Vec<RustPeer>,
    /// Human-readable diagnostics (a skipped/unspawnable extension) — the
    /// core logs each; none is fatal.
    pub diagnostics: Vec<String>,
}

/// Absolute (cwd-joined if relative) + lexical normalization.
fn absolutize(cwd: &Path, p: &Path) -> PathBuf {
    normalize_lexical(&if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    })
}

/// Lexical normalization (collapse `.`/`..`, no symlink resolution) —
/// matches upstream `path.resolve` for dedup + the explicit list.
fn normalize_lexical(p: &Path) -> PathBuf {
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    for comp in p.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str().to_owned()),
        }
    }
    PathBuf::from_iter(out)
}

fn is_ext_file(name: &str) -> bool {
    name.ends_with(".ts") || name.ends_with(".js")
}

/// Upstream `readPiManifest`'s `extensions` field: `package.json` →
/// `.pi.extensions` (a non-empty array of strings), else `None`.
fn read_pi_extensions(package_json: &Path) -> Option<Vec<String>> {
    let raw = std::fs::read_to_string(package_json).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let arr = v.get("pi")?.get("extensions")?.as_array()?;
    if arr.is_empty() || !arr.iter().all(|x| x.is_string()) {
        return None;
    }
    Some(
        arr.iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
    )
}

/// Upstream `resolveExtensionEntries`: a directory's extension entry points
/// — `package.json` `pi.extensions` (existing, in declared order), else
/// `index.ts`, else `index.js`, else none.
fn resolve_extension_entries(dir: &Path) -> Vec<PathBuf> {
    let pkg = dir.join("package.json");
    if pkg.is_file() {
        if let Some(entries) = read_pi_extensions(&pkg) {
            let resolved: Vec<PathBuf> = entries
                .iter()
                .map(|e| normalize_lexical(&dir.join(e)))
                .filter(|p| p.exists())
                .collect();
            if !resolved.is_empty() {
                return resolved;
            }
        }
    }
    let idx_ts = dir.join("index.ts");
    if idx_ts.exists() {
        return vec![idx_ts];
    }
    let idx_js = dir.join("index.js");
    if idx_js.exists() {
        return vec![idx_js];
    }
    Vec::new()
}

/// `dir`'s entries as (name, path), sorted alphabetically by name
/// (deterministic; the WP-1208 scan order).
fn read_dir_sorted(dir: &Path) -> Option<Vec<(String, PathBuf)>> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for e in std::fs::read_dir(dir).ok()? {
        let e = e.ok()?;
        entries.push((e.file_name().to_string_lossy().into_owned(), e.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Some(entries)
}

/// True when `p` is an existing executable (unix: any execute bit; other
/// platforms: existence is the check — Windows has no mode bits).
fn bin_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.exists()
    }
}

/// Dedup state across the three scan locations (upstream dedupes by
/// `path.resolve`; here by lexical absolute path, per kind).
#[derive(Default)]
struct Seen {
    ts: HashSet<PathBuf>,
    rust: HashSet<PathBuf>,
}

/// Core-owned discovery + classification + (Rust) trust gate.
///
/// `cwd` = the project directory, `agent_dir` = the agent directory
/// (absolute or cwd-relative), `ext_dirs` = the `--extension-dir` values in
/// order, `project_trusted` = the WP-1102 resolution. E5S12 slice B:
/// [`discover_scoped`] adds `no_discovery` (the `-ne/--no-extensions` skip
/// of the project + agent scopes); this wrapper keeps the 4-arg form
/// (test-only since the CLI moved to `discover_scoped`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn discover(
    cwd: &Path,
    agent_dir: &Path,
    ext_dirs: &[String],
    project_trusted: bool,
) -> Discovery {
    discover_scoped(cwd, agent_dir, ext_dirs, project_trusted, false)
}

/// Like [`discover`], with the E5S12 slice B `no_discovery` skip
/// (`-ne/--no-extensions`: the project + agent scopes are not scanned;
/// the explicit CLI scope in `ext_dirs` still loads).
pub fn discover_scoped(
    cwd: &Path,
    agent_dir: &Path,
    ext_dirs: &[String],
    project_trusted: bool,
    no_discovery: bool,
) -> Discovery {
    let cwd = normalize_lexical(cwd);
    let agent_dir = absolutize(&cwd, agent_dir);
    let mut ts: Vec<PathBuf> = Vec::new();
    let mut rust: Vec<RustPeer> = Vec::new();
    let mut diags: Vec<String> = Vec::new();
    let mut seen = Seen::default();
    // Project scope is gated when the project is untrusted: the Rust peers
    // are never spawned (zero effect); the TS entries are still passed —
    // the sidecar's `projectTrusted` gate excludes them (unchanged).
    let gate_project = !project_trusted;

    // E5S12 slice B (`-ne/--no-extensions`, upstream noExtensions): the
    // project + agent discovery is skipped entirely; the explicit CLI
    // scope (`--extension-dir` + `-e` paths, step 3) still loads
    // (upstream: "Explicit -e paths still load").
    if !no_discovery {
        // 1. Project scope.
        let proj_ext = cwd.join(".pi").join("extensions");
        discover_in_dir(
            &proj_ext,
            gate_project,
            &mut ts,
            &mut rust,
            &mut diags,
            &mut seen,
        );

        // 2. Agent scope.
        let agent_ext = agent_dir.join("extensions");
        discover_in_dir(&agent_ext, false, &mut ts, &mut rust, &mut diags, &mut seen);
    }

    // 3. CLI scope, in the given order.
    for d in ext_dirs {
        let p = absolutize(&cwd, Path::new(d));
        if p.is_dir() {
            if p.join(MANIFEST_FILE).is_file() {
                // The configured path is itself a Rust extension.
                add_rust(&p, false, &mut rust, &mut diags, &mut seen);
            } else {
                let entries = resolve_extension_entries(&p);
                if entries.is_empty() {
                    // A container dir: discover its files/subdirs.
                    discover_in_dir(&p, false, &mut ts, &mut rust, &mut diags, &mut seen);
                } else {
                    for e in entries {
                        add_ts_one(&e, &mut ts, &mut seen);
                    }
                }
            }
        } else if p.is_file() {
            add_ts_one(&p, &mut ts, &mut seen);
        } else {
            diags.push(format!("extension path does not exist: {}", p.display()));
        }
    }

    Discovery {
        ts,
        rust,
        diagnostics: diags,
    }
}

/// Walk one extension directory (one level, no recursion): files → TS,
/// subdirs → Rust (manifest) or TS (entries).
fn discover_in_dir(
    dir: &Path,
    gate_project: bool,
    ts: &mut Vec<PathBuf>,
    rust: &mut Vec<RustPeer>,
    diags: &mut Vec<String>,
    seen: &mut Seen,
) {
    if !dir.is_dir() {
        return;
    }
    let Some(entries) = read_dir_sorted(dir) else {
        return;
    };
    for (name, p) in entries {
        let Some(ft) = std::fs::metadata(&p).ok().map(|m| m.file_type()) else {
            continue; // broken symlink / unreadable
        };
        if ft.is_file() {
            if is_ext_file(&name) {
                add_ts_one(&p, ts, seen);
            }
        } else if ft.is_dir() {
            if p.join(MANIFEST_FILE).is_file() {
                add_rust(&p, gate_project, rust, diags, seen);
            } else {
                for e in resolve_extension_entries(&p) {
                    add_ts_one(&e, ts, seen);
                }
            }
        }
    }
}

/// Classify a directory as a Rust peer: trust gate → parse manifest →
/// resolve + check the `bin`. Any failure is a diagnostic + skip (the other
/// extensions still load).
fn add_rust(
    dir: &Path,
    gate_project: bool,
    rust: &mut Vec<RustPeer>,
    diags: &mut Vec<String>,
    seen: &mut Seen,
) {
    if !seen.rust.insert(dir.to_path_buf()) {
        return; // already discovered from an earlier location
    }
    // Trust gate (ADR 0004): project-scope Rust extensions are inert
    // unless the project is trusted — never spawned (zero effect).
    if gate_project {
        diags.push(format!(
            "trust gate: Rust extension {} skipped (untrusted project scope)",
            dir.display()
        ));
        return;
    }
    let mpath = dir.join(MANIFEST_FILE);
    let raw = match std::fs::read_to_string(&mpath) {
        Ok(r) => r,
        Err(e) => {
            diags.push(format!(
                "Rust extension {}: cannot read {}: {e} — skipped",
                dir.display(),
                mpath.display()
            ));
            return;
        }
    };
    let manifest = match parse_manifest(&raw) {
        Ok(m) => m,
        Err(e) => {
            diags.push(format!(
                "Rust extension {}: manifest {e} — skipped",
                dir.display()
            ));
            return;
        }
    };
    let bin = match manifest.resolve_bin(dir) {
        Some(b) => b,
        None => {
            diags.push(format!(
                "Rust extension {} ({}): no `bin` for target {TARGET} — skipped",
                dir.display(),
                manifest.name
            ));
            return;
        }
    };
    // The windows `.exe` fallback (cargo emits `<name>.exe` there) —
    // the manifest keeps the bare name on every platform.
    let bin = resolve_executable(&bin, cfg!(windows));
    if !bin.exists() {
        diags.push(format!(
            "Rust extension {} ({}): bin {} missing — skipped",
            dir.display(),
            manifest.name,
            bin.display()
        ));
        return;
    }
    if !bin_executable(&bin) {
        diags.push(format!(
            "Rust extension {} ({}): bin {} not executable — skipped",
            dir.display(),
            manifest.name,
            bin.display()
        ));
        return;
    }
    rust.push(RustPeer {
        dir: dir.to_path_buf(),
        manifest,
        bin,
    });
}

fn add_ts_one(p: &Path, ts: &mut Vec<PathBuf>, seen: &mut Seen) {
    let p = normalize_lexical(p);
    if seen.ts.insert(p.clone()) {
        ts.push(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-discovery-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// An executable dummy `bin` file (exists + unix exec bit).
    fn make_bin(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut m = fs::metadata(&p).unwrap().permissions();
            m.set_mode(0o755);
            fs::set_permissions(&p, m).unwrap();
        }
        p
    }

    fn write_manifest(dir: &Path, body: &str) {
        fs::write(dir.join(MANIFEST_FILE), body).unwrap();
    }

    // --- manifest parsing ---

    #[test]
    fn manifest_string_bin() {
        let m = parse_manifest(
            r#"name = "demo"
description = "a demo"
bin = "demo-bin""#,
        )
        .unwrap();
        assert_eq!(m.name, "demo");
        assert_eq!(m.description.as_deref(), Some("a demo"));
        assert_eq!(m.bin, BinSpec::Single("demo-bin".into()));
        let d = tmp("m1");
        assert_eq!(m.resolve_bin(&d), Some(d.join("demo-bin")));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn manifest_table_bin_resolves_target() {
        // Table keyed by the REAL current target + a foreign one: the
        // resolution must pick the current target's entry on every platform.
        let m = parse_manifest(&format!(
            r#"name = "demo"
[bin]
"{TARGET}" = "current"
"foreign-target" = "foreign"
"#,
        ))
        .unwrap();
        match &m.bin {
            BinSpec::Triple(t) => {
                assert_eq!(t.len(), 2);
                assert_eq!(
                    m.resolve_bin(Path::new("/ext")),
                    Some(PathBuf::from("/ext/current"))
                );
            }
            other => panic!("expected a table bin, got {other:?}"),
        }
    }

    #[test]
    fn manifest_table_bin_missing_target() {
        let m = parse_manifest(
            r#"name = "d"
[bin]
"no-such-target" = "x""#,
        )
        .unwrap();
        assert!(m.resolve_bin(Path::new("/e")).is_none());
    }

    #[test]
    fn manifest_errors() {
        assert!(
            parse_manifest("description = \"x\"\nbin = \"y\"").is_err(),
            "missing name"
        );
        assert!(parse_manifest("name = \"x\"").is_err(), "missing bin");
        assert!(
            parse_manifest("name = 5\nbin = \"y\"").is_err(),
            "name not a string"
        );
        assert!(
            parse_manifest("name = \"x\"\n[bin]\n[a] = \"y\"").is_err(),
            "unknown section"
        );
        assert!(
            parse_manifest("name = \"x\"\nbin = \"y\"\n[bin]\nz = \"w\"").is_err(),
            "bin both"
        );
        assert!(
            parse_manifest("name = \"x\"\nfoo = \"y\"\nbin = \"z\"").is_err(),
            "unknown key"
        );
    }

    #[test]
    fn manifest_escapes() {
        let m = parse_manifest(
            r#"name = "a\"b\\c"
bin = "b""#,
        )
        .unwrap();
        assert_eq!(m.name, "a\"b\\c");
    }

    /// The windows `.exe` fallback (a bin that exists only as
    /// `name.exe`), tested against a fabricated dir so it runs on every
    /// platform: the suffix-only bin resolves with the fallback on,
    /// stays "missing" (bare path kept for the diagnostic) with it off;
    /// a bare name resolves either way, and the bare path wins when
    /// both exist (the suffix is a fallback, not a rename).
    #[test]
    fn resolves_exe_suffix_and_bare_name() {
        let d = tmp("exe");
        fs::write(d.join("only.exe"), "#!/bin/sh\nexit 0\n").unwrap();
        assert_eq!(
            resolve_executable(&d.join("only"), true),
            d.join("only.exe"),
            "suffix-only bin resolves with the windows fallback"
        );
        assert_eq!(
            resolve_executable(&d.join("only"), false),
            d.join("only"),
            "without the fallback the bare path is kept for the diagnostic"
        );
        let bare = make_bin(&d, "bare");
        assert_eq!(
            resolve_executable(&bare, true),
            bare,
            "bare name resolves with the fallback"
        );
        assert_eq!(
            resolve_executable(&bare, false),
            bare,
            "bare name resolves without the fallback"
        );
        let both = make_bin(&d, "both");
        fs::write(d.join("both.exe"), "x").unwrap();
        assert_eq!(
            resolve_executable(&both, true),
            both,
            "the bare path wins when both exist"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn manifest_string_raw_control_chars() {
        // Raw control chars (except a legal raw tab) are a clean error,
        // not silent acceptance.
        for c in ['\u{0}', '\u{1}', '\u{1f}', '\u{7f}'] {
            let e = parse_manifest(&format!("name = \"a{c}b\"\nbin = \"y\"")).unwrap_err();
            assert!(e.starts_with("raw control char"), "control {c:?}: {e}");
        }
        // A raw tab is legal TOML and stays accepted.
        assert_eq!(
            parse_manifest("name = \"a\tb\"\nbin = \"y\"").unwrap().name,
            "a\tb"
        );
        // The `\u0000` escape is an escaped NUL — fine.
        assert_eq!(
            parse_manifest("name = \"\\u0000\"\nbin = \"y\"")
                .unwrap()
                .name,
            "\0"
        );
    }

    #[test]
    fn manifest_bom_prefixed_parses() {
        // A UTF-8 BOM at the start is stripped (friendly, not an error).
        let m = parse_manifest("\u{feff}name = \"x\"\nbin = \"y\"").unwrap();
        assert_eq!(m.name, "x");
        assert_eq!(m.bin, BinSpec::Single("y".into()));
    }

    #[test]
    fn manifest_empty_bin_table_names_the_section() {
        // An empty `[bin]` table names the empty section, not a
        // missing `bin` key.
        let e = parse_manifest("name = \"a\"\n[bin]").unwrap_err();
        assert!(e.contains("`bin` table is empty"), "{e}");
    }

    // --- discovery + classification ---

    #[test]
    fn discovers_ts_in_all_three_scopes_in_order() {
        let d = tmp("t1");
        let cwd = d.join("proj");
        let agent = d.join("agent");
        fs::create_dir_all(cwd.join(".pi/extensions")).unwrap();
        fs::create_dir_all(agent.join("extensions")).unwrap();
        fs::write(cwd.join(".pi/extensions/p.ts"), "").unwrap();
        fs::write(agent.join("extensions/a.ts"), "").unwrap();
        let cli_dir = cwd.join("cli");
        fs::create_dir_all(&cli_dir).unwrap();
        fs::write(cli_dir.join("c.ts"), "").unwrap();

        let res = discover(
            &cwd,
            &agent,
            &[cli_dir.to_string_lossy().into_owned()],
            true,
        );
        assert_eq!(
            res.ts,
            vec![
                cwd.join(".pi/extensions/p.ts"),
                agent.join("extensions/a.ts"),
                cli_dir.join("c.ts"),
            ],
            "order: project → agent → cli"
        );
        assert!(res.rust.is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn subdirs_with_index_and_manifest() {
        let d = tmp("t2");
        let cwd = d.join("proj");
        let ext = cwd.join(".pi/extensions");
        fs::create_dir_all(ext.join("with-idx")).unwrap();
        fs::write(ext.join("with-idx/index.ts"), "").unwrap();
        // package.json pi.extensions takes precedence over index.
        fs::create_dir_all(ext.join("with-pkg")).unwrap();
        fs::write(ext.join("with-pkg/index.ts"), "").unwrap();
        fs::write(
            ext.join("with-pkg/package.json"),
            r#"{"pi":{"extensions":["./entry.ts"]}}"#,
        )
        .unwrap();
        fs::write(ext.join("with-pkg/entry.ts"), "").unwrap();
        // a subdir with neither index nor package.json → not discovered.
        fs::create_dir_all(ext.join("plain")).unwrap();
        fs::write(ext.join("plain/readme.md"), "").unwrap();

        let res = discover(&cwd, &d.join("agent"), &[], true);
        assert_eq!(
            res.ts,
            vec![ext.join("with-idx/index.ts"), ext.join("with-pkg/entry.ts"),],
            "index + declared entry, plain dir skipped: {res:?}"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn classifies_rust_peer_from_manifest() {
        let d = tmp("t3");
        let cwd = d.join("proj");
        let agent = d.join("agent");
        let ext = agent.join("extensions");
        fs::create_dir_all(&ext).unwrap();
        let rdir = ext.join("my-rust");
        fs::create_dir_all(&rdir).unwrap();
        make_bin(&rdir, "my-rust");
        write_manifest(
            &rdir,
            "name = \"my-rust\"\ndescription = \"a rust ext\"\nbin = \"my-rust\"\n",
        );
        // A TS file next to it in the same dir.
        fs::write(ext.join("sib.ts"), "").unwrap();

        let res = discover(&cwd, &agent, &[], true);
        assert_eq!(res.ts, vec![ext.join("sib.ts")]);
        assert_eq!(res.rust.len(), 1, "{:?}", res.diagnostics);
        assert_eq!(res.rust[0].dir, rdir);
        assert_eq!(res.rust[0].manifest.name, "my-rust");
        assert_eq!(res.rust[0].bin, rdir.join("my-rust"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extension_dir_file_and_rust_dir() {
        let d = tmp("t4");
        let cwd = d.join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let agent = d.join("agent");
        fs::create_dir_all(&agent).unwrap();
        // --extension-dir pointing at a bare file.
        let file = d.join("solo.ts");
        fs::write(&file, "").unwrap();
        // --extension-dir pointing at a Rust extension dir (manifest at root).
        let rdir = d.join("rustext");
        fs::create_dir_all(&rdir).unwrap();
        make_bin(&rdir, "rustext");
        write_manifest(&rdir, "name = \"rustext\"\nbin = \"rustext\"\n");

        let res = discover(
            &cwd,
            &agent,
            &[
                file.to_string_lossy().into_owned(),
                rdir.to_string_lossy().into_owned(),
            ],
            true,
        );
        assert_eq!(res.ts, vec![file]);
        assert_eq!(res.rust.len(), 1);
        assert_eq!(res.rust[0].dir, rdir);
        let _ = fs::remove_dir_all(&d);
    }

    // --- trust gate (Rust) ---

    #[test]
    fn project_rust_gated_when_untrusted() {
        let d = tmp("t5");
        let cwd = d.join("proj");
        let ext = cwd.join(".pi/extensions");
        fs::create_dir_all(&ext).unwrap();
        let rdir = ext.join("projrust");
        fs::create_dir_all(&rdir).unwrap();
        make_bin(&rdir, "projrust");
        write_manifest(&rdir, "name = \"projrust\"\nbin = \"projrust\"\n");
        // Also a project-scope TS (passed to the sidecar regardless).
        fs::write(ext.join("projts.ts"), "").unwrap();

        // Untrusted: the Rust one is skipped (diagnostic), the TS one is kept.
        let untrusted = discover(&cwd, &d.join("agent"), &[], false);
        assert!(untrusted.rust.is_empty(), "{untrusted:?}");
        assert!(
            untrusted
                .diagnostics
                .iter()
                .any(|x| x.contains("trust gate") && x.contains("projrust")),
            "{:?}",
            untrusted.diagnostics
        );
        assert_eq!(untrusted.ts, vec![ext.join("projts.ts")]);

        // Trusted: the Rust one is spawned.
        let trusted = discover(&cwd, &d.join("agent"), &[], true);
        assert_eq!(trusted.rust.len(), 1, "{:?}", trusted.diagnostics);
        assert_eq!(trusted.rust[0].dir, rdir);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn agent_and_cli_rust_load_unconditionally() {
        let d = tmp("t6");
        let cwd = d.join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let agent = d.join("agent");
        let agent_ext = agent.join("extensions");
        fs::create_dir_all(&agent_ext).unwrap();
        let ar = agent_ext.join("agentrust");
        fs::create_dir_all(&ar).unwrap();
        make_bin(&ar, "agentrust");
        write_manifest(&ar, "name = \"agentrust\"\nbin = \"agentrust\"\n");
        let cr = d.join("clirust");
        fs::create_dir_all(&cr).unwrap();
        make_bin(&cr, "clirust");
        write_manifest(&cr, "name = \"clirust\"\nbin = \"clirust\"\n");

        // Untrusted project: agent + cli Rust still load.
        let res = discover(&cwd, &agent, &[cr.to_string_lossy().into_owned()], false);
        assert_eq!(res.rust.len(), 2, "{:?}", res.diagnostics);
        let _ = fs::remove_dir_all(&d);
    }

    // --- clean errors (no crash, others load) ---

    #[test]
    fn missing_bin_is_a_clean_diagnostic() {
        let d = tmp("t7");
        let cwd = d.join("proj");
        let agent = d.join("agent");
        let ext = agent.join("extensions");
        fs::create_dir_all(&ext).unwrap();
        let rdir = ext.join("nobb");
        fs::create_dir_all(&rdir).unwrap();
        write_manifest(&rdir, "name = \"nobb\"\nbin = \"does-not-exist\"\n");
        // A healthy Rust ext in the same dir must still load.
        let good = ext.join("good");
        fs::create_dir_all(&good).unwrap();
        make_bin(&good, "good");
        write_manifest(&good, "name = \"good\"\nbin = \"good\"\n");

        let res = discover(&cwd, &agent, &[], true);
        assert_eq!(res.rust.len(), 1, "{:?}", res.diagnostics);
        assert_eq!(res.rust[0].manifest.name, "good");
        assert!(
            res.diagnostics
                .iter()
                .any(|x| x.contains("nobb") && x.contains("missing")),
            "{:?}",
            res.diagnostics
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn non_executable_bin_is_a_clean_diagnostic() {
        let d = tmp("t8");
        let cwd = d.join("proj");
        let agent = d.join("agent");
        let ext = agent.join("extensions");
        fs::create_dir_all(&ext).unwrap();
        let rdir = ext.join("noexec");
        fs::create_dir_all(&rdir).unwrap();
        let bin = rdir.join("noexec");
        fs::write(&bin, "#!/bin/sh\n").unwrap(); // exists, NOT executable
        write_manifest(&rdir, "name = \"noexec\"\nbin = \"noexec\"\n");

        let res = discover(&cwd, &agent, &[], true);
        assert!(res.rust.is_empty(), "{res:?}");
        assert!(
            res.diagnostics
                .iter()
                .any(|x| x.contains("noexec") && x.contains("not executable")),
            "{:?}",
            res.diagnostics
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn malformed_manifest_is_a_clean_diagnostic() {
        let d = tmp("t9");
        let cwd = d.join("proj");
        let agent = d.join("agent");
        let ext = agent.join("extensions");
        fs::create_dir_all(&ext).unwrap();
        let rdir = ext.join("bad");
        fs::create_dir_all(&rdir).unwrap();
        make_bin(&rdir, "bad");
        write_manifest(&rdir, "bin = \"bad\"\n"); // missing name

        let res = discover(&cwd, &agent, &[], true);
        assert!(res.rust.is_empty(), "{res:?}");
        assert!(
            res.diagnostics.iter().any(|x| x.contains("bad")),
            "{:?}",
            res.diagnostics
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn nonexistent_extension_dir_is_a_diagnostic() {
        let d = tmp("t10");
        let cwd = d.join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let res = discover(&cwd, &d.join("agent"), &["no/such/dir".into()], true);
        assert!(
            res.diagnostics.iter().any(|x| x.contains("does not exist")),
            "{:?}",
            res.diagnostics
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn dedup_same_path_across_scopes() {
        let d = tmp("t11");
        let cwd = d.join("proj");
        let agent = d.join("agent");
        // Put the same TS file in the agent dir and point --extension-dir at
        // it: it is discovered once.
        let agent_ext = agent.join("extensions");
        fs::create_dir_all(&agent_ext).unwrap();
        let f = agent_ext.join("dup.ts");
        fs::write(&f, "").unwrap();

        let res = discover(&cwd, &agent, &[f.to_string_lossy().into()], true);
        assert_eq!(res.ts, vec![f], "deduped: {res:?}");
        let _ = fs::remove_dir_all(&d);
    }
}
