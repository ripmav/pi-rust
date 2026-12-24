//! E7S6 — the file layout e2e: the canonical config/data/state/cache
//! resolution as the BINARY resolves it — the deep-data-dir socket
//! short-path symlink (a data dir over the `sun_path` limit →
//! `serve`/`start` bind through the link; `status`/`list`/`paths`
//! connect through it — A3), the 0700 rule on every dir pi-rust creates
//! (A2), the home/filesystem-root refusals (A2), the `paths`/`status`
//! reporting of the four kinds (A4 — including M-3: state/cache are
//! mapped + reported, NOT created), and the Windows documented no-op
//! (the pipe name is a fixed-length hash — the deep dir works with no
//! link at all).
//!
//! The story's acceptance (docs/epics.md — Epic E7, E7S6): "config/data/
//! state/cache layout (macOS + XDG) mapped to pi-rust paths; private
//! dirs (0700); socket short-path symlink". The pure-resolver unit
//! tests (all platform branches + the XDG semantics + the override
//! precedence) live in `src/server/layout.rs` + `src/server/shortlink.rs`
//! `mod tests`; this file drives the real binary. The matrix is
//! `docs/tests/e7s6-file-layout.md`.
//!
//! Harness notes (the e7s2/e7s5 patterns):
//! - Every `pi-rust` invocation carries the TEST's env (HOME + the
//!   private runtime dir move the layout under the test's dirs; on
//!   Windows the child carries the test's USERPROFILE + LOCALAPPDATA —
//!   the product's Windows env reads, bug-round-1 L-03/L-04; the
//!   runner's XDG data/state/cache + LOCALAPPDATA vars would move the
//!   reported defaults away) and captures stdout AND
//!   stderr through TEMP FILES with a BOUNDED wait (the e7s5 bug-5 rule:
//!   a stdout PIPE never reaches EOF when the CLI spawns the long-lived
//!   chain — the handle-inheritance leak).
//! - The test process's OWN env is never mutated (no `set_var` races
//!   with the suite's parallel tests) — every env decision travels on
//!   the child `Command`.
//! - The deep data dir is built up to (but not including) the final
//!   segment — `serve`/`supervise` create that one privately (0700, the
//!   A2 assertion). The runtime stand-in is 0700 (the link folder's
//!   parent must be private — p4's `checkPrivate`).
//! - Platform gating follows the e7s3 pattern: the symlink tests are
//!   `#[cfg(unix)]` (the Windows channel is a named pipe — the
//!   documented no-op gets its own `#[cfg(windows)]` test); the layout
//!   reporting + the refusals are cross-platform.
//! - The [`Cleanup`] guard runs ONLY while unwinding (the e7s5 shape):
//!   a bounded `stop` + the pid-file backstop + the direct child's kill
//!   and the temp root's removal — a failed test leaves no orphaned
//!   chain and no litter.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_pi-rust");

/// The ready/refusal poll budget (the e7s2/e7s3 loaded-runner posture).
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// The per-invocation bound for one `pi-rust` call (the e7s5 bug-5
/// rule): a call past this bound is hung — the child is killed and the
/// test FAILS naming the invocation.
const RUN_CLI_TIMEOUT: Duration = Duration::from_secs(120);

/// The per-phase progress marker (the e7s5 instrumentation): cargo
/// prints a FAILED test's captured output, so the markers turn any
/// bounded failure into a named phase.
fn phase(what: &str) {
    eprintln!("[e7s6] phase: {what}");
}

/// The env every `pi-rust` invocation carries: HOME moves the layout's
/// home under the test's dirs; `runtime` (POSIX) is the private
/// `$XDG_RUNTIME_DIR` stand-in the short link lives under; the runner's
/// XDG data/state/cache vars are REMOVED (they would move the reported
/// defaults) and the agent-dir env is removed (the flags decide).
/// Windows (bug-round-1 L-03/L-04): the child carries the TEST's
/// USERPROFILE (home_dir) + LOCALAPPDATA (the product honors it —
/// absolute moves the kind, paths.md), else the runner's real values
/// leak in. `home: None` strips HOME/USERPROFILE (the stripped-env
/// case — bug-round-1 #4's regression).
#[derive(Clone)]
struct TestEnv {
    /// The fake home (None = the child env carries NO HOME/USERPROFILE).
    home: Option<PathBuf>,
    runtime: Option<PathBuf>,
}

impl TestEnv {
    /// The env on a child command (the test process's own env is never
    /// mutated — every decision travels on the child).
    fn apply(&self, cmd: &mut Command) {
        match &self.home {
            Some(h) => {
                cmd.env("HOME", h);
            }
            None => {
                cmd.env_remove("HOME");
            }
        }
        cmd.env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("PI_CODING_AGENT_SESSION_DIR");
        // Windows: the product's Windows branches read USERPROFILE
        // (home_dir — src/server/layout.rs) and LOCALAPPDATA (the data
        // base — absolute moves the kind, paths.md); the child carries
        // the TEST's values (the fake home's), never the runner's.
        if cfg!(windows) {
            match &self.home {
                Some(h) => {
                    cmd.env("USERPROFILE", h)
                        .env("LOCALAPPDATA", h.join("AppData").join("Local"));
                }
                None => {
                    cmd.env_remove("USERPROFILE").env_remove("LOCALAPPDATA");
                }
            }
        } else {
            cmd.env_remove("LOCALAPPDATA");
        }
        match &self.runtime {
            Some(r) => {
                cmd.env("XDG_RUNTIME_DIR", r);
            }
            None => {
                cmd.env_remove("XDG_RUNTIME_DIR");
            }
        }
    }
}

/// One `pi-rust` invocation's result (stdout AND stderr captured — the
/// e7s5 shape).
struct CliOut {
    success: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// A bounded `pi-rust` invocation with the test env (the e7s5 run_cli
/// shape: temp-file captures + the named-failure bound).
fn run_cli(args: &[&str], env: &TestEnv) -> CliOut {
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let out_path = std::env::temp_dir().join(format!("pi-e7s6-out-{tag}.log"));
    let err_path = std::env::temp_dir().join(format!("pi-e7s6-err-{tag}.log"));
    phase(&format!("pi-rust {args:?}"));
    let out_file = std::fs::File::create(&out_path).expect("create the stdout capture");
    let err_file = std::fs::File::create(&err_path).expect("create the stderr capture");
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    env.apply(&mut cmd);
    let mut child = cmd.spawn().expect("spawn pi-rust");
    let deadline = Instant::now() + RUN_CLI_TIMEOUT;
    let status = loop {
        match child.try_wait().expect("try_wait on pi-rust") {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "pi-rust {args:?} did not exit within {RUN_CLI_TIMEOUT:?} — killed \
                         (the phase markers above name where the test hung)"
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let stdout = std::fs::read_to_string(&out_path).unwrap_or_default();
    let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);
    CliOut {
        success: status.success(),
        code: status.code(),
        stdout,
        stderr,
    }
}

/// A fresh SHORT temp dir for one test (all the test's dirs live under
/// the returned root — one cleanup; the name is SHORT on purpose: the
/// link path `<runtime>/pi-rust/<16 hex>/server.sock` must itself fit
/// the socket limit on macOS).
fn root(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "e7s6-{tag}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A dir made 0700 (the private stand-ins — the link folder's parent
/// must be private to the user, p4's `checkPrivate`; the default umask
/// is not).
#[cfg(unix)]
fn private_dir(path: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path.to_path_buf()
}

/// The deep data dir (the over-limit case): the segment chain is built
/// up to (but NOT including) the final segment — `serve`/`supervise`
/// create that one privately (0700, the A2 assertion). The final
/// socket path (`<final>/server.sock`) exceeds this system's
/// `MAX_SOCKET_PATH_BYTES` by at least one byte, well under PATH_MAX.
#[cfg(unix)]
fn deep_data_dir(base: &Path, tag: &str) -> PathBuf {
    use pi_rust::server::MAX_SOCKET_PATH_BYTES;
    let name = "data-final";
    let mut path = base.join(format!("e7s6-deep-{tag}"));
    std::fs::create_dir_all(&path).unwrap();
    let mut i = 0;
    while path.as_os_str().len() + 1 + name.len() <= MAX_SOCKET_PATH_BYTES {
        path = path.join(format!("deep-segment-{i:04}"));
        std::fs::create_dir_all(&path).unwrap();
        i += 1;
    }
    path.join(name)
}

/// The short link's name: the first 16 hex digits of the SHA-256 of
/// the data dir's encoded path (the `shortlink.rs` contract — pinned
/// here from outside, the e2e's job).
#[cfg(unix)]
fn link_name(data_dir: &Path) -> String {
    use sha2::Digest;
    use std::os::unix::ffi::OsStrExt;
    let digest = sha2::Sha256::digest(data_dir.as_os_str().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..16].to_string()
}

/// The macOS link folder — the REAL per-user temporary folder
/// (`getconf DARWIN_USER_TEMP_DIR` + the family): the product reads NO
/// variable on macOS (p4's rule — its darwin branch precedes the
/// XDG_RUNTIME_DIR branch), so the test's fake stand-in is never
/// consulted there and the link lands HERE (bug-round-1 CI-1 — the test
/// must assert + clean up where the product ACTUALLY places it). The
/// trust check mirrors the product's (getconf's output is another
/// program's); the hash name is deterministic per data dir — safe.
#[cfg(target_os = "macos")]
fn macos_link_folder() -> PathBuf {
    let out = std::process::Command::new("/usr/bin/getconf")
        .arg("DARWIN_USER_TEMP_DIR")
        .output()
        .expect("running getconf DARWIN_USER_TEMP_DIR");
    let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(said.starts_with('/'), "getconf said {said:?}");
    PathBuf::from(said).join("pi-rust")
}

/// The platform's default STATE/CACHE kinds under a home (the layout
/// table — the XDG vars are removed by [`TestEnv::apply`], so these are
/// the pinned defaults; macOS reads no variable).
fn default_state(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library").join("Logs").join("pi-rust")
    } else if cfg!(windows) {
        home.join("AppData")
            .join("Local")
            .join("pi-rust")
            .join("logs")
    } else {
        home.join(".local").join("state").join("pi-rust")
    }
}

fn default_cache(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library").join("Caches").join("pi-rust")
    } else if cfg!(windows) {
        home.join("AppData")
            .join("Local")
            .join("pi-rust")
            .join("cache")
    } else {
        home.join(".cache").join("pi-rust")
    }
}

/// A spawned foreground `serve` child (the e7s2 shape: stderr to a file
/// — the death text stays readable; the [`Cleanup`] guard owns the
/// kill on a failed test).
struct ServeProc {
    child: Child,
    stderr_path: PathBuf,
    exited: bool,
}

fn spawn_serve(data_dir: &Path, agent_dir: &Path, env: &TestEnv) -> ServeProc {
    phase("spawn pi-rust serve");
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let stderr_path = std::env::temp_dir().join(format!("pi-e7s6-serve-{tag}.log"));
    let mut cmd = Command::new(BIN);
    cmd.args(["serve", "--data-dir"])
        .arg(data_dir)
        .args(["--agent-dir"])
        .arg(agent_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            std::fs::File::create(&stderr_path).expect("create the serve stderr capture"),
        ));
    env.apply(&mut cmd);
    let child = cmd.spawn().expect("spawn pi-rust serve");
    ServeProc {
        child,
        stderr_path,
        exited: false,
    }
}

impl ServeProc {
    fn stderr_text(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    /// Hard-kill + reap (the explicit teardown; marks the guard off).
    fn kill_and_reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.exited = true;
    }
}

impl Drop for ServeProc {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_file(&self.stderr_path);
    }
}

/// The unwinding guard (the e7s5 Cleanup shape): ONLY while panicking —
/// a bounded `stop` (the product's own path; the data dir is explicit,
/// so no env is needed for it), the pid-file backstop (a live
/// supervisor the stop did not reach), the direct serve child's kill,
/// and the temp root's removal. A happy-path test cleans up explicitly
/// and calls [`Cleanup::done`].
struct Cleanup {
    root: PathBuf,
    data_dir: PathBuf,
    env: TestEnv,
    serve: Option<ServeProc>,
    done: bool,
}

impl Cleanup {
    fn new(root: PathBuf, data_dir: PathBuf, env: TestEnv) -> Self {
        Cleanup {
            root,
            data_dir,
            env,
            serve: None,
            done: false,
        }
    }

    /// Attach the foreground serve child (the guard kills it unwinding).
    fn with_serve(mut self, serve: ServeProc) -> Self {
        self.serve = Some(serve);
        self
    }

    /// The test cleaned up explicitly (the guard then skips its own).
    fn done(&mut self) {
        self.done = true;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.done || !std::thread::panicking() {
            return;
        }
        let dir = self.data_dir.display().to_string();
        // The CLI stop first (the product's own path — bounded; the
        // unsupervised case refuses harmlessly).
        let _ = run_cli(&["stop", "--data-dir", &dir], &self.env);
        // The pid-file backstop: a live supervisor the stop did not
        // reach (POSIX: SIGTERM — the watcher kills the child's group;
        // Windows: taskkill /F — the e7s5 teardown posture).
        let pid_path = self.data_dir.join("supervisor.pid");
        if let Ok(content) = std::fs::read_to_string(&pid_path) {
            if let Some(pid) = content.split_whitespace().next() {
                #[cfg(unix)]
                let _ = Command::new("kill").args(["-TERM", pid]).status();
                #[cfg(not(unix))]
                let _ = Command::new("taskkill").args(["/PID", pid, "/F"]).status();
            }
        }
        // The direct serve child (the group form on POSIX while it is
        // alive — the e7s3 guard's order: the zombie keeps the pgid
        // reserved).
        if let Some(mut serve) = self.serve.take() {
            if !serve.exited {
                #[cfg(unix)]
                let _ = Command::new("kill")
                    .args(["-KILL", &format!("-{}", serve.child.id())])
                    .status();
                serve.kill_and_reap();
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Wait until `status` answers (the server is ready); returns the
/// status payload (`--json`). `serve` (the foreground shape) is named
/// in the failure message with its captured stderr — the typed startup
/// error (the E7S6 refusal's `[core] fatal:` line) is otherwise
/// invisible (the e7s2 fix-round-2 lesson).
fn wait_ready(data_dir: &Path, env: &TestEnv, serve: Option<&ServeProc>) -> Value {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let out = run_cli(
            &[
                "status",
                "--data-dir",
                &data_dir.to_string_lossy(),
                "--json",
            ],
            env,
        );
        if out.success {
            return serde_json::from_str(out.stdout.trim())
                .unwrap_or_else(|e| panic!("the status answer is no JSON ({e})"));
        }
        if Instant::now() >= deadline {
            let serve_text = match serve {
                Some(s) => format!(" — the serve child's stderr: {}", s.stderr_text()),
                None => String::new(),
            };
            panic!(
                "the server did not become ready within {READY_TIMEOUT:?}{serve_text} — the \
                 last status run exited {:?}: {}",
                out.code, out.stderr
            );
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// A3 (POSIX): a data dir deep enough to exceed the socket-path limit —
/// `serve` binds through the short link, `status`/`list`/`paths` connect
/// through it; the link + the folder + the placed socket are asserted
/// from outside (the name is the hash contract, the folder is 0700, the
/// socket file lives in the REAL data dir, which pi-rust created 0700).
#[cfg(unix)]
#[test]
fn e2e_a_deep_data_dir_serves_and_answers_through_the_short_link() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let root = root("dl");
    let runtime = private_dir(&root.join("rt"));
    let home = root.join("hm");
    std::fs::create_dir_all(&home).unwrap();
    let agent = root.join("ag");
    let data = deep_data_dir(&root, "dl");
    let env = TestEnv {
        home: Some(home.clone()),
        runtime: Some(runtime.clone()),
    };
    let mut cleanup = Cleanup::new(root.clone(), data.clone(), env.clone());

    // The setup's own sanity: the socket path is over the limit, the
    // final segment does not exist yet (serve creates it).
    phase("setup: the deep data dir");
    assert!(
        data.join("server.sock").as_os_str().len() > pi_rust::server::MAX_SOCKET_PATH_BYTES,
        "the test's deep dir must exceed the limit: {}",
        data.display()
    );
    assert!(!data.exists(), "the final segment is serve's to create");

    // serve (foreground, backgrounded) → ready over the channel — the
    // serve side binds through the link; the status side connects
    // through it.
    let serve = spawn_serve(&data, &agent, &env);
    let status = wait_ready(&data, &env, Some(&serve));
    cleanup.serve = Some(serve);
    assert!(status.get("pid").is_some(), "the status payload: {status}");

    // The link: <link folder>/pi-rust/<sha256(data)[..16]> → the data
    // dir; the folder is a user-owned 0700 dir. The folder is the
    // stand-in on Linux ($XDG_RUNTIME_DIR — the product's branch);
    // macOS reads NO variable (p4's rule — the product's darwin branch
    // precedes the XDG_RUNTIME_DIR branch) and uses the REAL per-user
    // temporary folder (getconf DARWIN_USER_TEMP_DIR), so the test must
    // assert where the product ACTUALLY placed the link (bug-round-1
    // L-01: the fake stand-in is never consulted on macOS — the
    // wait_ready pass-through proved the mechanism; only the assertion's
    // location was wrong). The hash name is deterministic per data dir —
    // safe to assert + clean up there.
    phase("assert: the short link");
    #[cfg(target_os = "macos")]
    let folder = macos_link_folder();
    #[cfg(not(target_os = "macos"))]
    let folder = runtime.join("pi-rust");
    let link = folder.join(link_name(&data));
    assert!(link.is_symlink(), "the link exists: {}", link.display());
    assert_eq!(std::fs::read_link(&link).unwrap(), data);
    let folder_md = std::fs::symlink_metadata(&folder).unwrap();
    assert!(folder_md.is_dir(), "the link folder is a directory");
    assert_eq!(
        folder_md.permissions().mode() & 0o777,
        0o700,
        "the link folder pi-rust creates is 0700"
    );

    // The socket file lives in the REAL data dir (the link holds no
    // state); the data dir pi-rust created is 0700 (A2).
    phase("assert: the placed socket + the 0700 data dir");
    let sock_md = std::fs::symlink_metadata(data.join("server.sock")).unwrap();
    assert!(sock_md.file_type().is_socket(), "server.sock is a socket");
    let data_md = std::fs::metadata(&data).unwrap();
    assert_eq!(
        data_md.permissions().mode() & 0o777,
        0o700,
        "the data dir pi-rust creates is 0700"
    );

    // The queries answer THROUGH the link: `list` (the empty store) +
    // `paths`/`status` (the canonical layout — the DATA kind is the
    // deep override; state/cache are the home defaults, mapped not
    // created — M-3).
    phase("assert: list/paths/status through the link");
    let list = run_cli(
        &["list", "--data-dir", &data.to_string_lossy(), "--json"],
        &env,
    );
    assert!(list.success, "list answers: {}", list.stderr);
    assert_eq!(
        serde_json::from_str::<Value>(list.stdout.trim()).unwrap(),
        serde_json::json!([]),
        "the empty store"
    );
    let paths = run_cli(
        &["paths", "--data-dir", &data.to_string_lossy(), "--json"],
        &env,
    );
    assert!(paths.success, "paths answers: {}", paths.stderr);
    let p: Value = serde_json::from_str(paths.stdout.trim()).unwrap();
    assert_eq!(Path::new(p["data_dir"].as_str().unwrap()), data);
    assert_eq!(Path::new(p["agent_dir"].as_str().unwrap()), agent);
    assert_eq!(
        Path::new(p["state_dir"].as_str().unwrap()),
        default_state(&home)
    );
    assert_eq!(
        Path::new(p["cache_dir"].as_str().unwrap()),
        default_cache(&home)
    );
    assert_eq!(
        Path::new(p["socket"].as_str().unwrap()),
        data.join("server.sock")
    );
    assert_eq!(
        Path::new(p["pid_file"].as_str().unwrap()),
        data.join("supervisor.pid")
    );
    // M-3: state/cache are mapped + reported, NOT created.
    assert!(
        !default_state(&home).exists(),
        "the state dir is NOT created (M-3)"
    );
    assert!(
        !default_cache(&home).exists(),
        "the cache dir is NOT created (M-3)"
    );

    // The teardown: the serve child is gone (the lock's file stays —
    // the stale-cleanup path owns it, the E7S1 rule).
    phase("teardown");
    let mut cleanup = cleanup;
    if let Some(mut serve) = cleanup.serve.take() {
        serve.kill_and_reap();
    }
    cleanup.done();
    // The macOS link lives in the REAL per-user temp folder (outside the
    // test's root): remove it explicitly (a leftover would be remade on
    // the next run anyway — deterministic hash name — but the test
    // leaves no litter). Linux's link sits under `root` (removed with it).
    #[cfg(target_os = "macos")]
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&root);
}

/// A3 (POSIX, the supervised surface): `start`/`stop` round-trip through
/// a deep data dir — the start-check's `ping`, the pid file and the
/// stop all work through the link (the E7S5 surface on the E7S6 path).
#[cfg(unix)]
#[test]
fn e2e_a_supervised_start_and_stop_round_trip_through_a_deep_data_dir() {
    let root = root("sd");
    let runtime = private_dir(&root.join("rt"));
    let home = root.join("hm");
    std::fs::create_dir_all(&home).unwrap();
    let agent = root.join("ag");
    let data = deep_data_dir(&root, "sd");
    let env = TestEnv {
        home: Some(home.clone()),
        runtime: Some(runtime.clone()),
    };
    let mut cleanup = Cleanup::new(root.clone(), data.clone(), env.clone());

    // The cold start (the chain creates the deep data dir privately —
    // the e7s5 cold-start shape on the deep path).
    phase("start");
    let start = run_cli(
        &[
            "start",
            "--data-dir",
            &data.to_string_lossy(),
            "--agent-dir",
            &agent.to_string_lossy(),
        ],
        &env,
    );
    assert!(
        start.success,
        "start serves through the link: {}{}",
        start.stdout, start.stderr
    );
    assert!(
        start.stdout.contains("the server serves (pid "),
        "the confirmation: {}",
        start.stdout
    );

    // The channel answers through the link; the pid file lives in the
    // deep data dir (the contract's name — E7S3/E7S5).
    phase("assert: status + the pid file");
    let status = wait_ready(&data, &env, None);
    assert!(status.get("pid").is_some(), "the status payload: {status}");
    let pid_file = data.join("supervisor.pid");
    assert!(pid_file.exists(), "the pid file is in the data dir");

    // The stop: the supervisor + the serve child go down; the pid file
    // goes with them; the channel reads nobody.
    phase("stop");
    let stop = run_cli(&["stop", "--data-dir", &data.to_string_lossy()], &env);
    assert!(stop.success, "stop: {}{}", stop.stdout, stop.stderr);
    assert!(
        stop.stdout.contains("the server stopped"),
        "{}",
        stop.stdout
    );
    assert!(!pid_file.exists(), "the pid file is gone");
    let after = run_cli(&["status", "--data-dir", &data.to_string_lossy()], &env);
    assert!(!after.success, "no server answers after the stop");

    cleanup.done();
    // The macOS link lives in the REAL per-user temp folder (outside the
    // test's root): the supervised run MAKES one (the deep data dir is
    // over the limit) even though this test asserts no link — remove it
    // explicitly (bug-round-1 CI-1's note: a leftover would litter the
    // per-user temp; the next run remakes it anyway — deterministic
    // hash name — but the test leaves no litter). Linux's link sits
    // under `root` (removed with it).
    #[cfg(target_os = "macos")]
    let _ = std::fs::remove_file(macos_link_folder().join(link_name(&data)));
    let _ = std::fs::remove_dir_all(&root);
}

/// A4 (cross-platform): `paths` + `status` report the canonical layout
/// — all four kinds (the DATA kind = the `--data-dir` override, the
/// CONFIG kind = the agent dir, the STATE/CACHE kinds = the pinned
/// platform defaults under the test HOME), the config-path components,
/// the store, the socket and the pid-file location; M-3: state/cache
/// are NOT created.
#[test]
fn e2e_paths_and_status_report_the_canonical_layout() {
    let root = root("ly");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let agent = root.join("ag");
    let home = root.join("hm");
    std::fs::create_dir_all(&home).unwrap();
    let env = TestEnv {
        home: Some(home.clone()),
        runtime: None,
    };
    let serve = spawn_serve(&data, &agent, &env);
    let status = wait_ready(&data, &env, Some(&serve));
    let mut cleanup = Cleanup::new(root.clone(), data.clone(), env.clone()).with_serve(serve);

    // status: the E7S6 layout kinds (additive to the E7S2 field set).
    assert_eq!(
        Path::new(status["data_dir"].as_str().unwrap()),
        data,
        "the status data_dir: {status}"
    );
    assert_eq!(
        Path::new(status["agent_dir"].as_str().unwrap()),
        agent,
        "the status agent_dir: {status}"
    );
    assert_eq!(
        Path::new(status["state_dir"].as_str().unwrap()),
        default_state(&home),
        "the status state_dir: {status}"
    );
    assert_eq!(
        Path::new(status["cache_dir"].as_str().unwrap()),
        default_cache(&home),
        "the status cache_dir: {status}"
    );

    // paths: the full reported set (human rows + `--json`).
    let paths = run_cli(
        &["paths", "--data-dir", &data.to_string_lossy(), "--json"],
        &env,
    );
    assert!(paths.success, "paths answers: {}", paths.stderr);
    let p: Value = serde_json::from_str(paths.stdout.trim()).unwrap();
    for key in [
        "data_dir",
        "agent_dir",
        "state_dir",
        "cache_dir",
        "settings_path",
        "mcp_path",
        "auth_path",
        "store_path",
        "store_roots",
        "socket",
        "pid_file",
    ] {
        assert!(p.get(key).is_some(), "the payload lacks {key}: {p}");
    }
    assert_eq!(Path::new(p["data_dir"].as_str().unwrap()), data);
    assert_eq!(Path::new(p["agent_dir"].as_str().unwrap()), agent);
    assert_eq!(
        Path::new(p["state_dir"].as_str().unwrap()),
        default_state(&home)
    );
    assert_eq!(
        Path::new(p["cache_dir"].as_str().unwrap()),
        default_cache(&home)
    );
    // The config-path components stay under the agent dir (M-2 — the
    // config kind IS the agent dir, unchanged).
    assert_eq!(
        Path::new(p["settings_path"].as_str().unwrap()),
        agent.join("settings.json")
    );
    assert_eq!(
        Path::new(p["auth_path"].as_str().unwrap()),
        agent.join("auth.json")
    );
    assert_eq!(
        Path::new(p["socket"].as_str().unwrap()),
        data.join("server.sock")
    );
    assert_eq!(
        Path::new(p["pid_file"].as_str().unwrap()),
        data.join("supervisor.pid")
    );
    // M-3: the state/cache kinds are reported, NOT created.
    assert!(
        !default_state(&home).exists(),
        "the state dir is NOT created (M-3)"
    );
    assert!(
        !default_cache(&home).exists(),
        "the cache dir is NOT created (M-3)"
    );
    // The human form carries the layout rows.
    let human = run_cli(&["paths", "--data-dir", &data.to_string_lossy()], &env);
    assert!(human.success);
    for label in [
        "data dir",
        "agent dir",
        "state",
        "cache",
        "socket",
        "pid file",
    ] {
        assert!(
            human.stdout.contains(label),
            "the human rows lack {label}: {}",
            human.stdout
        );
    }

    phase("teardown");
    if let Some(mut serve) = cleanup.serve.take() {
        serve.kill_and_reap();
    }
    cleanup.done();
    let _ = std::fs::remove_dir_all(&root);
}

/// A2 (cross-platform): the data-dir refusals — the home dir and a
/// filesystem root are not pi-rust's own place (p4's `checkOwnPlace`):
/// `serve --data-dir <home>` / `--data-dir /` refuse with the typed
/// message (exit 1, before any bind).
#[test]
fn e2e_home_and_root_data_dirs_are_refused() {
    let root = root("rf");
    let home = root.join("hm");
    std::fs::create_dir_all(&home).unwrap();
    let agent = root.join("ag");
    let env = TestEnv {
        home: Some(home.clone()),
        runtime: None,
    };

    phase("serve --data-dir <home>");
    let out = run_cli(
        &[
            "serve",
            "--data-dir",
            &home.to_string_lossy(),
            "--agent-dir",
            &agent.to_string_lossy(),
        ],
        &env,
    );
    assert!(!out.success, "the home data dir is refused");
    assert_eq!(out.code, Some(1));
    assert!(
        out.stderr.contains("home dir") && out.stderr.contains("must be a directory"),
        "the refusal names the case: {}",
        out.stderr
    );

    #[cfg(unix)]
    {
        phase("serve --data-dir /");
        let out = run_cli(
            &[
                "serve",
                "--data-dir",
                "/",
                "--agent-dir",
                &agent.to_string_lossy(),
            ],
            &env,
        );
        assert!(!out.success, "the root data dir is refused");
        assert_eq!(out.code, Some(1));
        assert!(
            out.stderr.contains("filesystem root"),
            "the refusal names the case: {}",
            out.stderr
        );
    }

    // The Windows root arm (bug-round-1 L-04's optional half — the
    // reasoned-not-verified gap closed): `C:\` canonicalizes to itself
    // and has no parent — the same `check_own_place` root refusal fires.
    #[cfg(windows)]
    {
        phase("serve --data-dir C:\\");
        let out = run_cli(
            &[
                "serve",
                "--data-dir",
                r"C:\",
                "--agent-dir",
                &agent.to_string_lossy(),
            ],
            &env,
        );
        assert!(!out.success, "the root data dir is refused");
        assert_eq!(out.code, Some(1));
        assert!(
            out.stderr.contains("filesystem root"),
            "the refusal names the case: {}",
            out.stderr
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// The Windows documented no-op: the pipe name is a fixed-length hash
/// of the socket path — no `sun_path` limit, no symlink; a deep data
/// dir works DIRECTLY (the e7s6 divergence: the short-link mechanism is
/// POSIX-only, `src/server/pipe.rs`).
#[cfg(windows)]
#[test]
fn e2e_a_deep_data_dir_works_on_windows_without_a_link() {
    let root = root("wd");
    let home = root.join("hm");
    std::fs::create_dir_all(&home).unwrap();
    let agent = root.join("ag");
    // A deep dir (past every POSIX limit — the Windows channel does not
    // care: the pipe name hashes the path).
    let mut data = root.join("e7s6-deep-wd");
    std::fs::create_dir_all(&data).unwrap();
    for i in 0..12 {
        data = data.join(format!("deep-segment-{i:04}"));
        std::fs::create_dir_all(&data).unwrap();
    }
    let data = data.join("data-final");
    let env = TestEnv {
        home: Some(home.clone()),
        runtime: None,
    };
    let serve = spawn_serve(&data, &agent, &env);
    let status = wait_ready(&data, &env, Some(&serve));
    let mut cleanup = Cleanup::new(root.clone(), data.clone(), env.clone()).with_serve(serve);

    assert!(status.get("pid").is_some(), "the status payload: {status}");
    let paths = run_cli(
        &["paths", "--data-dir", &data.to_string_lossy(), "--json"],
        &env,
    );
    assert!(paths.success, "paths answers: {}", paths.stderr);
    let p: Value = serde_json::from_str(paths.stdout.trim()).unwrap();
    assert_eq!(Path::new(p["data_dir"].as_str().unwrap()), data);
    assert_eq!(
        Path::new(p["socket"].as_str().unwrap()),
        data.join("server.sock")
    );

    phase("teardown");
    if let Some(mut serve) = cleanup.serve.take() {
        serve.kill_and_reap();
    }
    cleanup.done();
    let _ = std::fs::remove_dir_all(&root);
}

/// Bug-round-1 #4 regression: a HOME-less env (the systemd/cron/stripped-
/// env case) + explicit `--data-dir`/`--agent-dir` must SERVE — the
/// layout resolution is LAZY (the flag wins; home is not hard-required),
/// and the REPORTED state/cache kinds degrade (null — nothing creates or
/// reads them, M-3). The child env strips HOME (Linux-testable: the
/// finding's shape; Windows would strip USERPROFILE too, but the
/// mechanism is the same `home_dir()` the pure resolver reads).
#[cfg(unix)]
#[test]
fn e2e_serve_with_an_explicit_data_dir_needs_no_home() {
    let root = root("nh");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let agent = root.join("ag");
    let env = TestEnv {
        home: None, // HOME/USERPROFILE stripped from the child env
        runtime: None,
    };
    let serve = spawn_serve(&data, &agent, &env);
    let status = wait_ready(&data, &env, Some(&serve));
    let mut cleanup = Cleanup::new(root.clone(), data.clone(), env.clone()).with_serve(serve);

    // The server serves on the explicit dir; the canonical resolution
    // (home) is NOT required.
    assert!(status.get("pid").is_some(), "the status payload: {status}");
    assert_eq!(
        Path::new(status["data_dir"].as_str().unwrap()),
        data,
        "the status data_dir: {status}"
    );
    // The degraded REPORTED kinds (bug-round-1 #4): home unset → the
    // state/cache kinds have no default → null (the human form renders
    // `-`); nothing was created for them (M-3 holds either way).
    assert!(
        status["state_dir"].is_null(),
        "the degraded state kind: {status}"
    );
    assert!(
        status["cache_dir"].is_null(),
        "the degraded cache kind: {status}"
    );

    phase("teardown");
    if let Some(mut serve) = cleanup.serve.take() {
        serve.kill_and_reap();
    }
    cleanup.done();
    let _ = std::fs::remove_dir_all(&root);
}

/// Bug-round-1 #5 regression (the DISCRIMINATING shape): the wake must
/// not depend on the short link still being there AND on an external
/// connector happening to show up. A foreground (unsupervised) `serve` on
/// a deep data dir → DELETE the link → SIGTERM the child DIRECTLY (no
/// stop CLI, no supervisor, no ping probe to wake the loop): the serve
/// child must still exit GRACEFULLY — [`ServerChannel::stop`]'s wake
/// re-resolves (the link's hash name is deterministic — a remake is not
/// stale), the accept loop ends, the socket file is RELEASED (exit 0).
/// Pre-fix the wake failed silently (ENOENT ignored), the blocking
/// accept loop never re-checked the stop flag, and the process ignored
/// the signal — this test waits for an exit that never comes.
/// Gated to Linux (the finding's linux-testable shape — the
/// XDG_RUNTIME_DIR stand-in is the Linux link folder; macOS would need
/// the real per-user temp folder's cleanup).
#[cfg(target_os = "linux")]
#[test]
fn e2e_sigterm_exits_gracefully_when_the_link_was_deleted() {
    let root = root("lw");
    let runtime = private_dir(&root.join("rt"));
    let home = root.join("hm");
    std::fs::create_dir_all(&home).unwrap();
    let agent = root.join("ag");
    let data = deep_data_dir(&root, "lw");
    let env = TestEnv {
        home: Some(home.clone()),
        runtime: Some(runtime.clone()),
    };
    let mut cleanup = Cleanup::new(root.clone(), data.clone(), env.clone());

    let serve = spawn_serve(&data, &agent, &env);
    let status = wait_ready(&data, &env, Some(&serve));
    assert!(status.get("pid").is_some(), "the status payload: {status}");
    cleanup.serve = Some(serve);

    // The link exists (the setup); DELETE it mid-run (the macOS
    // per-user-temp-cleanup shape — the link file's removal, not the
    // data dir's).
    phase("assert: delete the link mid-run");
    let link = runtime.join("pi-rust").join(link_name(&data));
    assert!(link.is_symlink(), "the link exists before the delete");
    std::fs::remove_file(&link).unwrap();

    // SIGTERM the child DIRECTLY — nothing else may connect (a `status`
    // probe here would wake the loop through a recreated link and mask
    // the wake's own failure).
    phase("SIGTERM the serve child");
    let pid = {
        let ServeProc { child, .. } = cleanup.serve.as_mut().unwrap();
        child.id()
    };
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();

    // The graceful exit: within a bounded wait, the child exits 0 (its
    // own signal path) and RELEASES the socket file (the hard-kill
    // signature is a stale file left behind + a process that never
    // exits).
    phase("assert: the graceful exit");
    let deadline = Instant::now() + Duration::from_secs(10);
    let outcome = loop {
        let ServeProc { child, exited, .. } = cleanup.serve.as_mut().unwrap();
        if let Some(status) = child.try_wait().expect("try_wait on the serve child") {
            *exited = true;
            break Some(status);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let status = outcome.unwrap_or_else(|| {
        panic!(
            "the serve child did not exit within 10 s of SIGTERM — the wake's \
             re-resolve never reached the blocking accept loop"
        )
    });
    assert!(status.success(), "the graceful exit is exit 0: {status:?}");
    assert!(
        !data.join("server.sock").exists(),
        "the graceful exit RELEASED the socket file (the hard-kill signature \
         is a stale file left behind)"
    );

    cleanup.done();
    let _ = std::fs::remove_dir_all(&root);
}

/// Bug-round-1 #5 regression (the reviewer's supervised shape): a
/// supervised deep-dir run → DELETE the link mid-run → `stop` takes the
/// server down GRACEFULLY (exit 0, "the server stopped", the socket
/// file RELEASED — not the stale-file hard-kill signature). NOTE (the
/// fix round's experiment): the stop CLI's own ping probe (every
/// STOP_POLL = 100 ms) re-resolves through the link and wakes the
/// accept loop on its own, so this outcome holds even WITHOUT the
/// wake's re-resolve retry — the SUPERVISED path self-heals; the
/// discriminating pin is
/// `e2e_sigterm_exits_gracefully_when_the_link_was_deleted` (no
/// external connector). This test pins the user-visible outcome the
/// finding described (a future change to the stop-wait's probe or the
/// grace would turn it red).
#[cfg(target_os = "linux")]
#[test]
fn e2e_stop_wakes_the_server_even_when_the_link_was_deleted() {
    let root = root("lw2");
    let runtime = private_dir(&root.join("rt"));
    let home = root.join("hm");
    std::fs::create_dir_all(&home).unwrap();
    let agent = root.join("ag");
    let data = deep_data_dir(&root, "lw2");
    let env = TestEnv {
        home: Some(home.clone()),
        runtime: Some(runtime.clone()),
    };
    let mut cleanup = Cleanup::new(root.clone(), data.clone(), env.clone());

    phase("start");
    let start = run_cli(
        &[
            "start",
            "--data-dir",
            &data.to_string_lossy(),
            "--agent-dir",
            &agent.to_string_lossy(),
        ],
        &env,
    );
    assert!(start.success, "start: {}{}", start.stdout, start.stderr);
    let status = wait_ready(&data, &env, None);
    assert!(status.get("pid").is_some(), "the status payload: {status}");

    // The link exists (the setup); DELETE it mid-run (the Linux
    // /run/user-removal-at-last-logout shape — the link folder's
    // cleanup, not the data dir's).
    phase("assert: delete the link mid-run");
    let link = runtime.join("pi-rust").join(link_name(&data));
    assert!(link.is_symlink(), "the link exists before the delete");
    std::fs::remove_file(&link).unwrap();

    // The stop: the server goes down GRACEFULLY — the socket file is
    // RELEASED (removed by the exiting child), not left stale by a
    // SIGKILL escalation.
    phase("stop");
    let stop = run_cli(&["stop", "--data-dir", &data.to_string_lossy()], &env);
    assert!(stop.success, "stop: {}{}", stop.stdout, stop.stderr);
    assert!(
        stop.stdout.contains("the server stopped"),
        "{}",
        stop.stdout
    );
    assert!(
        !data.join("server.sock").exists(),
        "the graceful exit RELEASED the socket file (the hard-kill signature \
         is a stale file left behind)"
    );
    let after = run_cli(&["status", "--data-dir", &data.to_string_lossy()], &env);
    assert!(!after.success, "no server answers after the stop");

    cleanup.done();
    let _ = std::fs::remove_dir_all(&root);
}
