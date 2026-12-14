//! WP-1217: `pi-rust ext new <name>` — scaffolds a new **user extension**.
//!
//! The scaffolded crate is a standalone binary (NOT a member of any
//! workspace) that speaks the bridge protocol over stdio — the same
//! contract the core uses when it spawns the extension (discovered via
//! its [`pi-ext.toml`](discovery::MANIFEST_FILE) manifest; see
//! [ADR 0001](../docs/adr/0001-rust-extensions-as-bridge-subprocesses.md)
//! and [ADR 0004](../docs/adr/0004-rust-extensions-share-discovery-and-trust.md)).
//! The `pi-ext` user target (`pi_ext::process::run`) turns an
//! `Extension` impl into that process; the scaffold registers one of each
//! of the three API shapes (a tool, a command, an event handler) and
//! ships a standalone NDJSON harness (`tests/harness.rs`) that `cargo
//! test` drives against the built binary.
//!
//! The pi-ext dependency story (documented in `docs/ext-authoring.md`):
//! `pi-ext` is pre-stable 0.x and **not published on crates.io**, so the
//! scaffold writes a PATH dependency, resolved in this order:
//! `--pi-ext <path>` (resolved against the cwd); the installed-release
//! layout — the `pi-ext/` sources the release tarball ships next to the
//! running binary (`<exe dir>/pi-ext`, E5S19: authoring works from an
//! install, no checkout); the source tree the
//! running binary was built from (`<root>/target/{debug,release}/pi-rust`
//! → `<root>/pi-ext`); an enclosing pi-rust checkout found by walking up
//! from the cwd. When the resolved pi-ext sits in a checkout that
//! carries a `Cargo.lock`, the lock is copied into the scaffold,
//! filtered to the scaffold's dependency closure (its two direct deps,
//! their transitive build deps, pins byte-copied) and re-emitted at
//! lock `version = 3`: the standalone build then pins the same
//! dependency versions the checkout compiled (and, with a shared
//! `CARGO_TARGET_DIR`, reuses the same compiled artifacts) — without
//! workspace-member entries, and readable by cargo ≥ 1.63 (the
//! workspace lock is v4, which cargo < 1.78 rejects outright).

use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: pi-rust ext new <name> [--dir <path>] [--pi-ext <path>]

  <name>        the extension (and crate) name — a letter, then letters,
                digits, '-' or '_' (a valid cargo package + binary name)
  --dir <path>  scaffold into <path>/<name> (default: the current directory)
  --pi-ext <p>  the pi-ext crate to depend on (default: the pi-ext/ sources
                shipped next to the binary in an installed release, else the
                pi-rust checkout the binary was built from, or an enclosing
                checkout from the cwd). pi-ext is not published on crates.io
                (pre-stable 0.x).
";

/// A cargo package name: starts with a letter, then letters/digits/`-`/`_`.
fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b[0].is_ascii_alphabetic()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_')
}

/// Locate the `pi-ext` crate for the scaffold's path dependency.
/// Returns (the resolved crate dir, the checkout root when known — the
/// root is where the `Cargo.lock` copy comes from).
fn find_pi_ext(explicit: Option<&str>) -> Result<(PathBuf, Option<PathBuf>)> {
    if let Some(p) = explicit {
        let p = PathBuf::from(p);
        let abs = if p.is_absolute() {
            p
        } else {
            std::env::current_dir().context("cwd")?.join(p)
        };
        if !abs.join("Cargo.toml").is_file() {
            bail!(
                "--pi-ext {} is not a crate (no Cargo.toml) — point it at a pi-rust checkout's pi-ext/ directory",
                abs.display()
            );
        }
        // The checkout root (where the `Cargo.lock` copy comes from) is
        // the pi-ext dir's parent — the same derivation as the
        // auto-detect paths; a vendored copy without a sibling lock
        // simply skips the copy at the call site.
        let root = abs.parent().map(Path::to_path_buf);
        return Ok((abs, root));
    }
    // 1) The installed-release layout (E5S19): the release tarball ships
    //    the pi-ext/ crate SOURCES + the workspace Cargo.lock next to the
    //    binary (.github/workflows/release.yml, Stage + package) — the
    //    install prefix resolves without any checkout (the root below is
    //    where the shipped lock comes from; the scaffold filters it as
    //    usual). A dev-checkout binary lives in target/{debug,release}/,
    //    which carries no pi-ext/ — the two layouts cannot collide.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("pi-ext").join("Cargo.toml").is_file() {
                return Ok((dir.join("pi-ext"), Some(dir.to_path_buf())));
            }
        }
    }
    // 2) The source tree the running binary was built from:
    //    <root>/target/{debug,release}/pi-rust → <root>/pi-ext.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(root) = exe
            .parent() // <root>/target/debug (or release)
            .and_then(Path::parent) // <root>/target
            .and_then(Path::parent)
        // <root>
        {
            if root.join("pi-ext").join("Cargo.toml").is_file() {
                return Ok((root.join("pi-ext"), Some(root.to_path_buf())));
            }
        }
    }
    // 3) Walk up from the cwd (the user is inside a pi-rust checkout).
    let mut dir = std::env::current_dir().context("cwd")?;
    for _ in 0..12 {
        if dir.join("pi-ext").join("Cargo.toml").is_file() {
            return Ok((dir.join("pi-ext"), Some(dir.to_path_buf())));
        }
        if !dir.pop() {
            break;
        }
    }
    bail!(
        "pi-ext not found — pass --pi-ext <path> to a pi-rust checkout's pi-ext/ crate (pi-ext is pre-stable 0.x and not published on crates.io; see docs/ext-authoring.md, 'The pi-ext dependency')"
    );
}

/// A path as a TOML basic-string value: forward slashes everywhere
/// (cargo accepts them on every platform; backslashes would need
/// escaping in a TOML basic string).
fn toml_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn write_file(path: &Path, content: &str) -> Result<()> {
    std::fs::write(path, content).map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))
}

/// The scaffold's direct dependencies — the roots of the lock
/// `filtered_lock` keeps (must match `scaffold_cargo_toml`'s
/// [dependencies]).
const SCAFFOLD_LOCK_ROOTS: &[&str] = &["pi-ext", "serde_json"];

/// The package names in a lock block's `dependencies` array: the first
/// token of each entry — `name`, `name version`, or `name version
/// (source…)` (the version/source are lock-internal; the name is what
/// selects the package entry).
fn lock_dep_names(block: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_deps = false;
    for line in block.lines() {
        let t = line.trim();
        if t.starts_with("dependencies") {
            // Single-line form: `dependencies = ["a", "b"]`.
            if let Some(s) = t
                .strip_prefix("dependencies = [")
                .and_then(|s| s.strip_suffix(']'))
            {
                for part in s.split(',') {
                    if let Some(n) = lock_dep_name(part) {
                        out.push(n);
                    }
                }
            } else {
                in_deps = true; // multi-line form: entries until `]`
            }
            continue;
        }
        if in_deps {
            if t == "]" || t == "]," {
                in_deps = false;
                continue;
            }
            if let Some(n) = lock_dep_name(t) {
                out.push(n);
            }
        }
    }
    out
}

fn lock_dep_name(s: &str) -> Option<String> {
    let s = s.trim().trim_end_matches(',').trim();
    let s = s.strip_prefix('"')?.strip_suffix('"')?;
    let n = s.split_whitespace().next()?.to_string();
    (!n.is_empty()).then_some(n)
}

/// The checkout's lock, filtered to the scaffold's dependency closure
/// (the roots + every package their `dependencies` reach) and re-emitted
/// at `version = 3`. Correct for the standalone crate (no
/// workspace-member entries — the workspace lock carries ~330 packages
/// the scaffold never uses) and readable by cargo ≥ 1.63 (the workspace
/// lock is v4 — cargo < 1.78 hard-errors on it). The kept blocks are
/// byte-copied, so the version pins are exactly the ones the checkout
/// compiled (the shared-`CARGO_TARGET_DIR` artifact reuse holds).
/// `None` when a root (or a reached dep) is missing from the lock — the
/// caller falls back to the full copy.
fn filtered_lock(raw: &str, roots: &[&str]) -> Option<String> {
    // The [[package]] blocks as (name, block-text); a blank line after a
    // block is part of that block's text (byte-copied fidelity).
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut cur: Option<(String, Vec<String>)> = None;
    for line in raw.lines() {
        if line == "[[package]]" {
            if let Some((n, l)) = cur.take() {
                blocks.push((n, l.join("\n")));
            }
            cur = Some((String::new(), vec![line.to_string()]));
        } else if let Some(c) = cur.as_mut() {
            c.1.push(line.to_string());
            // `name = "…"` — the package name field (dep entries start
            // with a quote, so they cannot match).
            if let Some(v) = line.strip_prefix("name = \"") {
                if let Some(end) = v.find('"') {
                    c.0.push_str(&v[..end]);
                }
            }
        }
    }
    if let Some((n, l)) = cur {
        blocks.push((n, l.join("\n")));
    }

    // The closure: roots + every package their dependencies reach.
    let mut by_name: HashMap<&str, &String> = HashMap::new();
    for (n, b) in &blocks {
        by_name.entry(n.as_str()).or_insert(b);
    }
    let mut keep: HashSet<String> = HashSet::new();
    let mut queue: Vec<String> = Vec::new();
    for r in roots {
        if !by_name.contains_key(r) {
            return None; // incomplete lock — full-copy fallback
        }
        keep.insert((*r).to_string());
        queue.push((*r).to_string());
    }
    while let Some(n) = queue.pop() {
        let Some(block) = by_name.get(n.as_str()) else {
            return None; // a dep without an entry — corrupt lock, fall back
        };
        for d in lock_dep_names(block) {
            if keep.insert(d.clone()) {
                queue.push(d);
            }
        }
    }

    let mut out = String::from(
        "# This file is automatically @generated by Cargo.\n\
         # It is not intended for manual editing.\n\
         version = 3\n\n",
    );
    for (n, block) in &blocks {
        if keep.contains(n.as_str()) {
            out.push_str(block);
        }
    }
    Some(out)
}

fn scaffold_cargo_toml(name: &str, pi_ext: &Path) -> String {
    format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2021"
description = "A pi-rust Rust extension"
publish = false

# Standalone crate: the empty [workspace] detaches this crate from any
# enclosing Cargo workspace (a real extension dir, e.g.
# ~/.pi/agent/extensions/<name>/, is not in the pi-rust workspace).
[workspace]

[dependencies]
# The extension framework — the user target (`pi_ext::process::run`)
# turns this binary into a bridge-v6-speaking process. pi-ext is NOT
# published on crates.io (pre-stable 0.x); this is a path dependency
# written by `pi-rust ext new` — see "The pi-ext dependency" in the
# pi-rust checkout's docs/ext-authoring.md.
pi-ext = {{ path = "{}" }}
serde_json = "1"
"#,
        toml_path(pi_ext)
    )
}

fn scaffold_manifest(name: &str) -> String {
    format!(
        r#"# The discovery marker (pi-rust src/discovery.rs): a directory carrying
# this file is a Rust extension — the core spawns `bin` and speaks the
# bridge protocol over its stdio. A relative `bin` is relative to THIS
# directory. The core does NOT build the extension — run `cargo build
# --release` first (the standalone harness in tests/harness.rs verifies
# the same code in debug mode).
name = "{name}"
description = "A pi-rust Rust extension"
bin = "target/release/{name}"
"#
    )
}

fn scaffold_main_rs(name: &str) -> String {
    MAIN_RS_TEMPLATE.replace("__NAME__", name)
}

fn scaffold_harness_rs(name: &str) -> String {
    HARNESS_RS_TEMPLATE.replace("__NAME__", name)
}

fn scaffold_readme(name: &str) -> String {
    README_TEMPLATE.replace("__NAME__", name)
}

const MAIN_RS_TEMPLATE: &str = r#"//! __NAME__ — a pi-rust user extension.
//!
//! A user extension is a SEPARATE PROCESS the core spawns (ADR 0001); it
//! speaks the bridge protocol over stdio (docs/bridge-protocol.md). This
//! skeleton registers one of each of the three API shapes:
//!
//! - a **tool** the model can call (`hello`),
//! - a **command** the user can run (`greet` — `/greet …` in the TUI,
//!   `--command greet …` on the CLI),
//! - an **event handler** (`on_session_start`).
//!
//! The full surface (decision events, the `ctx.ui` dialogs, providers,
//! MCP, flags, shortcuts) is documented in `pi-ext`'s rustdoc
//! (`pi_ext::pi`) and in the pi-rust checkout's docs/ext-authoring.md.

use pi_ext::pi::{
    Command, Extension, ExtensionContext, Pi, SessionStartEvent, Tool, ToolContext,
};
use pi_ext::wire::AgentToolResult;
use serde_json::{json, Value};

struct Ext;

impl Extension for Ext {
    /// The events this extension handles — the core only sends events
    /// that are listed here (and in its own catalog).
    fn events(&self) -> Vec<&'static str> {
        vec!["session_start"]
    }

    fn init(&mut self, pi: &mut Pi) {
        // 1) A tool: the model can call it (like the built-in read/write).
        pi.register_tool(Tool::new(
            "hello",
            "Say hello to someone",
            pi_ext::pi::schema::object(
                &[(
                    "name",
                    pi_ext::pi::schema::string(Some("Who to greet")),
                )],
                &["name"],
            ),
            |input: Value, _ctx: &ToolContext| {
                Box::pin(async move {
                    let name = input["name"].as_str().unwrap_or("world");
                    Ok(AgentToolResult::text(format!("Hello, {name}!")))
                })
            },
        ));

        // 2) A command: user-invoked (`/greet <args>` in the TUI).
        pi.register_command(Command::new(
            "greet",
            |args: String, _ctx: &ExtensionContext, _pi: &Pi| {
                Box::pin(async move { Some(json!({ "args": args })) })
            },
        )
        .with_description("Greet with args"));
    }

    // 3) An event handler (fire-and-forget): runs on session start.
    //    Decision handlers (on_tool_call, on_before_agent_start, …)
    //    return Option<…> — None keeps the protocol default.
    fn on_session_start(
        &self,
        _pi: &Pi,
        _event: &SessionStartEvent,
        _ctx: &ExtensionContext,
    ) {
        eprintln!("[__NAME__] session started");
    }
}

fn main() {
    // The user target: run the extension as a bridge-v6 process on
    // stdio — the same contract the core uses when it spawns it, and
    // what the standalone harness (tests/harness.rs) drives directly.
    pi_ext::process::run(Ext);
}
"#;

const HARNESS_RS_TEMPLATE: &str = r#"//! The standalone test harness: drives the extension binary directly
//! over NDJSON stdio — no pi-rust core, no Node sidecar. This is the
//! same contract the core uses when it spawns the extension
//! (docs/bridge-protocol.md, 'Handshake'): spawn → `init` → `ready` →
//! dispatch → `session_shutdown` (exit 0).
//!
//! `cargo test` from the extension dir builds the extension binary
//! (debug) and runs this against it — the scaffold's out-of-the-box
//! green check (WP-1217, E1S5).

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(15);

/// The extension process with line-oriented stdio.
struct Proc {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    rx: Receiver<String>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Proc {
    fn spawn_ext() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE___NAME__"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawning the extension binary");
        let stdout = child.stdout.take().expect("stdout pipe");
        let stdin = child.stdin.take().expect("stdin pipe");
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        let _ = tx.send(l);
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            rx,
        }
    }

    fn send(&mut self, v: &Value) {
        let mut line = v.to_string();
        line.push('\n');
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin
            .write_all(line.as_bytes())
            .expect("write to the extension's stdin");
        stdin.flush().expect("flush the extension's stdin");
    }

    /// One stdout line, parsed.
    fn next_line(&self, what: &str) -> Value {
        let line = self
            .rx
            .recv_timeout(TIMEOUT)
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("stdout line not JSON: {line}: {e}"))
    }

    /// The `init` handshake (protocol `protocol_version`; `extra` =
    /// extra top-level init fields, e.g. the core's v7 `extensions`
    /// list); returns the `ready` line.
    fn init(
        &mut self,
        protocol_version: u64,
        ui: &[&str],
        timeout_ms: u64,
        extra: Option<&Value>,
    ) -> Value {
        let mut init = json!({
            "id": "init-1",
            "type": "init",
            "protocolVersion": protocol_version,
            "capabilities": { "ui": ui, "timeoutMs": timeout_ms },
        });
        if let Some(x) = extra {
            for (k, v) in x.as_object().unwrap() {
                init[k] = v.clone();
            }
        }
        self.send(&init);
        let resp = self.next_line("init response");
        assert_eq!(resp["id"], "init-1", "init response id: {resp}");
        assert_eq!(resp["success"], json!(true), "init failed: {resp}");
        assert_eq!(resp["data"]["apiVersion"], json!(0), "apiVersion: {resp}");
        let ready = self.next_line("ready");
        assert_eq!(ready["type"], "ready", "ready first: {ready}");
        ready
    }

    /// Wait for the process to exit; expect `code`.
    fn wait_exit(&mut self, code: i32) {
        let status = self.child.wait().expect("waiting for the extension");
        assert_eq!(status.code(), Some(code), "exit code: {status}");
    }
}

/// The `init` handshake (protocol v6, the documented base): success +
/// `apiVersion: 0`, then the `ready` catalog with the skeleton's tool,
/// command and event.
#[test]
fn init_handshake_and_ready_catalog() {
    let mut p = Proc::spawn_ext();
    let ready = p.init(6, &[], 2000, None);
    assert_eq!(ready["apiVersion"], json!(0));
    assert_eq!(
        ready["extensions"][0]["path"].as_str().unwrap(),
        env!("CARGO_BIN_EXE___NAME__")
    );
    let tool_names: Vec<&str> = ready["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tool_names, vec!["hello"]);
    assert_eq!(
        ready["tools"][0]["parameters"]["required"],
        json!(["name"])
    );
    let cmd_names: Vec<&str> = ready["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(cmd_names, vec!["greet"]);
    let events: Vec<&str> = ready["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    assert_eq!(events, vec!["session_start"]);
}

/// The `extension_tool_call` round-trip: the `hello` tool's text result.
#[test]
fn tool_call_round_trip() {
    let mut p = Proc::spawn_ext();
    p.init(6, &[], 2000, None);
    p.send(&json!({
        "id": "tc-1",
        "type": "extension_tool_call",
        "toolCallId": "outer-1",
        "toolName": "hello",
        "input": { "name": "World" },
    }));
    let resp = p.next_line("extension_tool_call response");
    assert_eq!(resp["id"], "tc-1");
    assert_eq!(resp["success"], json!(true), "{resp}");
    assert_eq!(
        resp["data"]["content"][0]["text"].as_str().unwrap(),
        "Hello, World!"
    );
}

/// The `command` round-trip: the `greet` command echoes its args.
#[test]
fn command_round_trip() {
    let mut p = Proc::spawn_ext();
    p.init(6, &[], 2000, None);
    p.send(&json!({ "id": "g1", "type": "command", "name": "greet", "args": "x" }));
    let resp = p.next_line("command response");
    assert_eq!(resp["id"], "g1");
    assert_eq!(resp["success"], json!(true), "{resp}");
    assert_eq!(resp["data"]["args"], "x");
}

/// The `session_start` fire-and-forget event produces no response (the
/// process keeps serving), and `session_shutdown` ends the process with
/// exit 0.
#[test]
fn event_fire_and_forget_and_shutdown_exits_zero() {
    let mut p = Proc::spawn_ext();
    p.init(6, &[], 2000, None);
    p.send(&json!({
        "id": "ev-1",
        "type": "session_start",
        "event": { "type": "sessionStart", "reason": "startup" },
    }));
    p.send(&json!({ "id": "g2", "type": "command", "name": "greet", "args": "after-event" }));
    let resp = p.next_line("command after session_start");
    assert_eq!(resp["id"], "g2", "a fire-and-forget event must not produce a response");
    assert_eq!(resp["success"], json!(true));
    p.send(&json!({
        "id": "sh-1",
        "type": "session_shutdown",
        "event": { "type": "sessionShutdown", "reason": "user" },
    }));
    p.wait_exit(0);
}

/// The core speaks protocol v7 (v6 + the sidecar-only `extensions`
/// list): the extension accepts it and ignores the list.
#[test]
fn accepts_the_cores_v7_init() {
    let mut p = Proc::spawn_ext();
    let ready = p.init(
        7,
        &[],
        2000,
        Some(&json!({ "extensions": [{ "path": "/unused/ts.ts", "kind": "ts" }] })),
    );
    assert_eq!(ready["type"], "ready", "the v7 init must be accepted");
}
"#;

const README_TEMPLATE: &str = r#"# __NAME__

A pi-rust **user extension** — a separate process the core spawns over
the bridge protocol (scaffolded by `pi-rust ext new __NAME__`).

## Develop

```
cargo test
```

Builds the extension binary (debug) and runs the standalone NDJSON
harness in `tests/harness.rs` (`init` → `ready` → tool call → command →
event → `session_shutdown` — no pi-rust core and no Node needed).

## Install

```
cargo build --release
```

Then put this directory where the core scans for extensions:

| Location | Scope | Trust gate |
|---|---|---|
| `~/.pi/agent/extensions/__NAME__/` | agent | always loaded |
| `<project>/.pi/extensions/__NAME__/` | project | only when the project is trusted |
| `pi-rust --extension-dir <this dir>` | CLI | always loaded |

`pi-ext.toml` already points `bin` at `target/release/__NAME__` (relative
to this directory). Rebuild after changes — the core never builds
extensions.

## Run

```
pi-rust --prompt "say hello to Ada"          # the model can call the `hello` tool
pi-rust --command greet Ada --prompt "hi"    # run the `greet` command after ready
```

In the TUI, type `/greet Ada` at the prompt.

The full authoring guide (discovery, trust, the UI surface, versioning,
the standalone NDJSON protocol) is `docs/ext-authoring.md` in the
pi-rust checkout this extension was scaffolded from.
"#;

/// `pi-rust ext <args>` — the subcommand entry (WP-1217).
pub fn run(args: &[String]) -> Result<i32> {
    let mut name: Option<String> = None;
    let mut dir: Option<PathBuf> = None;
    let mut pi_ext: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "new" => {}
            "--dir" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("missing value for --dir\n{USAGE}"))?;
                dir = Some(PathBuf::from(v));
            }
            "--pi-ext" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("missing value for --pi-ext\n{USAGE}"))?;
                pi_ext = Some(v.clone());
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(0);
            }
            other if other.starts_with('-') => bail!("unknown option: {other}\n{USAGE}"),
            other => {
                if name.is_some() {
                    bail!("unexpected argument: {other}\n{USAGE}")
                }
                name = Some(other.to_string());
            }
        }
        i += 1;
    }
    let Some(name) = name else { bail!("{USAGE}") };
    if !valid_name(&name) {
        bail!(
            "invalid extension name '{name}' — a letter, then letters, digits, '-' or '_'\n{USAGE}"
        );
    }
    let (pi_ext_path, checkout_root) = find_pi_ext(pi_ext.as_deref())?;

    let base = dir.unwrap_or_else(|| PathBuf::from("."));
    let root = base.join(&name);
    // Refuse a NON-EMPTY target dir: the old guard only looked for a
    // Cargo.toml, so a prebuilt Rust extension (pi-ext.toml + bin/, no
    // Cargo.toml — legitimate: the core never builds) would be silently
    // clobbered, and a same-named TS extension (index.ts) would get a
    // pi-ext.toml injected — the Rust manifest wins in discovery, so
    // the TS extension is silently displaced. An empty (or
    // nonexistent) dir is a fine scaffold target.
    let mut conflicts: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.flatten().take(3) {
            conflicts.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    if !conflicts.is_empty() {
        bail!(
            "{} already exists and is not empty ({}) — refusing to overwrite an existing extension — remove it or scaffold into a different --dir",
            root.display(),
            conflicts.join(", ")
        );
    }
    std::fs::create_dir_all(root.join("src"))
        .with_context(|| format!("creating {}", root.display()))?;
    std::fs::create_dir_all(root.join("tests"))
        .with_context(|| format!("creating {}", root.display()))?;
    write_file(
        &root.join("Cargo.toml"),
        &scaffold_cargo_toml(&name, &pi_ext_path),
    )?;
    write_file(&root.join("pi-ext.toml"), &scaffold_manifest(&name))?;
    write_file(&root.join("src").join("main.rs"), &scaffold_main_rs(&name))?;
    write_file(
        &root.join("tests").join("harness.rs"),
        &scaffold_harness_rs(&name),
    )?;
    write_file(&root.join("README.md"), &scaffold_readme(&name))?;
    write_file(&root.join(".gitignore"), "/target\n")?;

    // The checkout's Cargo.lock, filtered to this scaffold's dependency
    // closure (see `filtered_lock`): pins the same versions the checkout
    // compiled (a fresh standalone resolution could pick newer versions
    // and force a cold download + compile of the whole tree), without
    // workspace-member entries, and readable by older cargo (v3, not the
    // workspace's v4).
    let mut lock_copied = false;
    if let Some(root_dir) = &checkout_root {
        let lock = root_dir.join("Cargo.lock");
        if let Ok(raw) = std::fs::read_to_string(&lock) {
            let content = filtered_lock(&raw, SCAFFOLD_LOCK_ROOTS).unwrap_or(raw);
            if std::fs::write(root.join("Cargo.lock"), &content).is_ok() {
                lock_copied = true;
            }
        }
    }

    println!("scaffolded {name} in {}", root.display());
    println!("  pi-ext: {}", pi_ext_path.display());
    if lock_copied {
        println!("  (the checkout's Cargo.lock was copied, filtered to the scaffold's deps — pinned versions)");
    }
    println!();
    println!("Next steps:");
    println!("  cd {name}");
    println!("  cargo test              # build + run the standalone harness");
    println!("  cargo build --release   # then install (pi-ext.toml already points at target/release/{name})");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_lock_keeps_the_dep_closure_only() {
        let raw = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "pi-rust"
version = "1.3.2"
dependencies = [
 "pi-ext",
 "reqwest",
]

[[package]]
name = "pi-ext"
version = "1.3.2"
dependencies = [
 "serde",
 "serde_json",
]

[[package]]
name = "reqwest"
version = "0.13.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"
dependencies = [
 "hyper",
]

[[package]]
name = "serde"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1111111111111111111111111111111111111111111111111111111111111111"
dependencies = [
 "serde_derive",
]

[[package]]
name = "serde_derive"
version = "1.0.210"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "2222222222222222222222222222222222222222222222222222222222222222"

[[package]]
name = "serde_json"
version = "1.0.154"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "3333333333333333333333333333333333333333333333333333333333333333"
dependencies = [
 "serde 1.0.210",
]
"#;
        let out = filtered_lock(raw, SCAFFOLD_LOCK_ROOTS).unwrap();
        // The closure: the roots + their transitive build deps…
        for n in ["pi-ext", "serde_json", "serde", "serde_derive"] {
            assert!(
                out.contains(&format!("name = \"{n}\"")),
                "keeps {n}:\n{out}"
            );
        }
        // …and nothing that only the workspace members use.
        for n in ["pi-rust", "reqwest"] {
            assert!(
                !out.contains(&format!("name = \"{n}\"")),
                "drops {n}:\n{out}"
            );
        }
        // Re-emitted at v3; the pins survive byte-copied.
        assert!(
            out.starts_with("# This file is automatically @generated by Cargo.\n"),
            "{out}"
        );
        assert!(out.contains("version = 3"), "{out}");
        assert!(out.contains("version = \"1.0.154\""), "{out}");
        assert!(!out.contains("version = 4"), "no v4 header: {out}");
        // A root missing from the lock → None (the caller falls back to
        // the full copy).
        assert!(filtered_lock(raw, &["no-such"]).is_none());
        // The single-line `dependencies = ["a"]` form.
        let single = "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\ndependencies = [\"b\"]\n\n[[package]]\nname = \"b\"\nversion = \"1.0.0\"\n";
        let out = filtered_lock(single, &["a"]).unwrap();
        assert!(out.contains("name = \"b\""), "{out}");
        assert!(!out.contains("version = 4"), "{out}");
    }
}
