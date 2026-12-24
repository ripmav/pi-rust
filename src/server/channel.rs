//! The private channel on POSIX: a unix domain socket at
//! `<data-dir>/server.sock` — listener, client and the single-instance
//! lock (E7S1; the p4 `local-socket.ts` pattern, rust-native).
//!
//! **Taking the socket** (the lock): listen on a temporary name beside
//! `server.sock`, then — under a short guard (a `create_new` lockfile;
//! p4 uses Chord's `processLock`, we stay stdlib-only) — probe the path:
//! a live process answers the connect probe → `Held` (the server does not
//! start); no listener answers → the file is a killed holder's → clean it
//! up and rename the temporary into place (atomic: the path is never
//! without a socket, and nobody else's file is removed). The cleanup is
//! threshold-based (the brief's requirement; p4 replaces at once): a dead
//! file older than [`LockPolicy::stale_after`] is removed immediately, a
//! newer one is re-probed until [`LockPolicy::stale_wait`] (the probe is
//! the primary signal — a listening socket answers `connect` the moment
//! it is bound, before any `accept` — the threshold is the safety margin).
//!
//! **Release** removes the file only while it is still its own (same
//! device + inode, the p4 guard) and runs again on `Drop` (the process's
//! exit removes it too, p4-style).
//!
//! **Serving:** one thread per connection; each connection reads NDJSON
//! request lines ([`crate::server::framing`]) and answers each with one
//! response line until the client disconnects. Request lines are capped at
//! [`MAX_LINE_BYTES`](crate::server::MAX_LINE_BYTES) (1 MiB) — an over-cap
//! line is answered with a typed error and the connection closed
//! (fix-round-1 #5). [`ServerChannel::stop`] wakes the accept loop (a
//! self-connect) and ends it; connection threads are NOT joined by `stop`
//! and neither threads nor fds are capped — a connection cap / idle read
//! timeout is an **E7S2 concern** (fix-round-1 #10, documented).
//! Transient accept errors (EMFILE/ENFILE under a connection burst) are
//! retried, not fatal (fix-round-1 #10).
//!
//! **Client:** [`ChannelClient`] (connect, request with a deadline,
//! graceful disconnect) and the one-shot [`exchange`] — p4's
//! `exchange`/`Reply` shape: [`Exchange::NobodyHeld`] (p4 `none`),
//! [`Exchange::TimedOut`] (p4 `silent`), [`Exchange::Answered`]. The
//! deadline covers write + answer (p4's one deadline for the whole
//! answer); the connect itself is a local-socket syscall that does not
//! block in practice (p4's async connect folds it into the deadline —
//! documented deviation).
//!
//! **Trust:** the data dir is 0700 — only the owner's user can make or
//! connect to a socket in it; every process of that user may ask, and no
//! token travels (the p4 trust model, verbatim).
//!
//! **Short paths (E7S6):** unix socket paths are length-limited
//! ([`crate::server::MAX_SOCKET_PATH_BYTES`]); a too-long path binds and
//! connects through p4's symlink SHORT PATH — [`socket_address`]
//! resolves the address (the path when it fits, else the same name
//! through a hash-named link to the data dir in a user-private folder;
//! [`crate::server::shortlink`]). The socket file stays in the real 0700
//! data dir (the link holds no state); a too-long path with no link
//! folder fails with the typed error (p4's wording shape).

use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::server::framing::{request_from_line, response_from_line, Request, Response};
use crate::server::shortlink::{bind_address, socket_address};
use crate::server::{
    ensure_data_dir, socket_path, MAX_LINE_BYTES, MAX_SOCKET_PATH_BYTES, SOCKET_NAME,
};

/// The outcome of taking the channel: [`Take::Taken`] (this process holds
/// it) or [`Take::Held`] (a live process holds it — the server must not
/// start).
#[derive(Debug)]
pub enum Take {
    /// This process took the channel; [`ServerChannel::release`] (or the
    /// drop) removes its file.
    Taken(ServerChannel),
    /// A live process holds the channel (the connect probe answered).
    Held,
}

/// The take's timing knobs. Defaults follow the p4 pattern (guard 10 s =
/// p4's `GUARD_MS`); the stale threshold is E7S1's addition (the brief):
/// the connect probe is the primary liveness signal, the age thresholds
/// are the safety margin around it.
#[derive(Debug, Clone)]
pub struct LockPolicy {
    /// A dead lock file at least this old is cleaned up at once.
    pub stale_after: Duration,
    /// A newer dead-looking file is re-probed until this deadline, then
    /// cleaned up anyway (the probe said no listener the whole time).
    pub stale_wait: Duration,
    /// How long a take waits for the guard lockfile. The guard spans the
    /// probe, a possible stale wait AND the rename (not just a probe and a
    /// rename — fix-round-1 #4), so this MUST exceed
    /// [`LockPolicy::stale_wait`]; [`ServerChannel::take_with`] enforces
    /// the invariant (p4's `GUARD_MS`).
    pub guard_wait: Duration,
}

impl Default for LockPolicy {
    fn default() -> Self {
        LockPolicy {
            // A listening socket answers connect the moment it is bound,
            // so a dead file is dead at any age — 1 s keeps an immediate
            // restart fast while the margin covers pathological cases.
            stale_after: Duration::from_secs(1),
            stale_wait: Duration::from_secs(5),
            guard_wait: Duration::from_secs(10),
        }
    }
}

/// The held channel: the listener, its path, the BIND ADDRESS (the
/// link-resolved path — [`socket_address`]; equals the path when it
/// fits), the file's identity (the release guard) and the stop flag.
#[derive(Debug)]
pub struct ServerChannel {
    listener: UnixListener,
    path: PathBuf,
    /// The address the socket is bound + connected by (E7S6 — the
    /// short link's path when the real one is too long; the wake-up
    /// connect and every client go through it).
    address: PathBuf,
    /// `(dev, ino)` of the socket file this channel placed — the release
    /// removes the file only while it is still its own (the p4 guard).
    identity: (u64, u64),
    stop: Arc<AtomicBool>,
}

impl ServerChannel {
    /// Takes the channel at [`socket_path`](crate::server::socket_path) in
    /// `data_dir` (creating the dir privately, 0700) under the default
    /// [`LockPolicy`].
    pub fn take(data_dir: &Path) -> Result<Take> {
        Self::take_with(data_dir, &LockPolicy::default())
    }

    /// Takes the channel under `policy` (see the module docs for the
    /// take/lock semantics).
    pub fn take_with(data_dir: &Path, policy: &LockPolicy) -> Result<Take> {
        // Invariant (fix-round-1 #4): the guard spans the whole stale wait,
        // so guard_wait <= stale_wait would let a second taker's age-based
        // takeover steal the guard mid-take — two takers in probe+rename
        // at once, the single-instance lock broken. Refuse the
        // misconfiguration instead.
        if policy.guard_wait <= policy.stale_wait {
            bail!(
                "LockPolicy invariant violated: guard_wait ({:?}) must exceed stale_wait ({:?}) \
                 — the take guard spans the stale wait",
                policy.guard_wait,
                policy.stale_wait
            );
        }
        ensure_data_dir(data_dir).context("creating the server data dir")?;
        let path = socket_path(data_dir);
        // E7S6: the BIND ADDRESS — `path` when it AND the take's
        // temporary name fit this system's socket paths, else the same
        // name through the short link to the data dir (a too-long path
        // with no link folder fails here with the typed error — p4's
        // `checkSocketPaths` budget rule, [`bind_address`]). Everything
        // below works on the address: the link resolves at the
        // filesystem level, so the temporary bind, the guard and the
        // placed file all land in the real 0700 data dir.
        let address = bind_address(&path).context("resolving the socket address")?;
        let guard = TakeGuard::acquire(&address, policy).context("taking the socket take guard")?;
        match placed(&address, policy)? {
            Placed::Held => {
                drop(guard);
                Ok(Take::Held)
            }
            Placed::Placed { listener, identity } => {
                drop(guard);
                Ok(Take::Taken(ServerChannel {
                    listener,
                    path,
                    address,
                    identity,
                    stop: Arc::new(AtomicBool::new(false)),
                }))
            }
        }
    }

    /// The channel's socket path (`<data-dir>/server.sock` — the
    /// channel's LOGICAL path; the bind address may be a short link's
    /// path when the real one is too long, E7S6).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The accept loop: one thread per connection, each answered by
    /// `handler` (one NDJSON request line in, one response line out, until
    /// the client disconnects). Blocks until [`ServerChannel::stop`] (the
    /// wake is a self-connect; the stopping connection is dropped, never
    /// answered).
    pub fn serve<F>(&self, handler: F) -> io::Result<()>
    where
        F: Fn(Request) -> Response + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        while !self.stop.load(Ordering::SeqCst) {
            let (stream, _addr) = match self.listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if is_transient_accept_error(&e) => {
                    // EMFILE/ENFILE under a connection burst is recoverable
                    // (fix-round-1 #10): retry after a short pause instead
                    // of killing the server. (A connection cap / idle
                    // timeout is an E7S2 concern — module docs.)
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Err(e) => return Err(e),
            };
            if self.stop.load(Ordering::SeqCst) {
                drop(stream); // the stop wake-up is never answered
                break;
            }
            let handler = Arc::clone(&handler);
            // A thread-spawn failure (resource exhaustion) costs this
            // connection, not the serve loop (fix-round-1 #10).
            if let Err(e) =
                std::thread::Builder::new().spawn(move || handle_connection(stream, handler))
            {
                crate::corelog::line(&format!(
                    "[core] server channel: dropping a connection — could not spawn its thread: {e}"
                ));
                std::thread::sleep(Duration::from_millis(50)); // no hot spin
            }
        }
        Ok(())
    }

    /// Ends [`ServerChannel::serve`] (idempotent): sets the stop flag and
    /// wakes the accept loop with a self-connect (through the BIND
    /// ADDRESS — the real path may be too long to connect, E7S6). Errors
    /// mean the loop already ended — fine — with ONE retry on a failed
    /// first connect (bug-round-1 #5): if the short link was DELETED
    /// mid-run (Linux's `/run/user` removed at last logout; macOS's
    /// per-user temp cleanup), the wake would never reach the blocking
    /// accept loop and the process would ignore the shutdown signal
    /// until some OTHER process happened to connect (the stop CLI's own
    /// ping probe masks the supervised case — its probe re-resolves
    /// through the link; an unsupervised `serve` has no such probe).
    /// A link REMAKE is not stale (the hash name is deterministic per
    /// data dir) — re-resolve (which remakes the link) and retry once,
    /// so the wake is robust on its own.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if UnixStream::connect(&self.address).is_ok() {
            return;
        }
        // The wake failed: the link may be gone — re-resolve (the
        // deterministic hash name; [`bind_address`] remakes the link)
        // and retry once. Still failing = the loop is already ended, or
        // the data dir itself is gone — the caller's escalation owns
        // that case (best effort, never a panic).
        if let Ok(address) = bind_address(&self.path) {
            let _ = UnixStream::connect(&address);
        }
    }

    /// Removes the channel's socket file **only while it is still its
    /// own** (same device + inode — a newer holder's file stays, the p4
    /// guard). Idempotent; [`Drop`] runs it too.
    pub fn release(&self) {
        remove_own_file(&self.path, self.identity);
    }
}

impl Drop for ServerChannel {
    fn drop(&mut self) {
        self.release();
    }
}

/// Whether an accept error is a transient resource exhaustion — EMFILE
/// (this process's fd limit) / ENFILE (system-wide) — recoverable under a
/// connection burst (fix-round-1 #10). The errno values are stable across
/// Linux/macOS/BSD (ENFILE 23, EMFILE 24) and the repo carries no libc
/// dep.
fn is_transient_accept_error(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(23) | Some(24)) // ENFILE | EMFILE
}

/// Whether the io error is `ENOTSOCK` — a non-socket file at the path
/// ("no socket there", p4's NOBODY set — fix-round-1 #9). The errno value
/// differs by platform (Linux/Android 38, macOS/BSD 88). Note (fix-round-3):
/// macOS's connect to a non-socket file actually reports ENOTCONN (38 THERE
/// — the macOS CI's "os error 38"), not ENOTSOCK; this arm stays for the
/// BSDs that report 88, and Linux's connect-to-a-file reports ECONNREFUSED
/// (mapped by kind to [`Exchange::NobodyHeld`]).
fn is_enotsock(e: &io::Error) -> bool {
    let enotsock = if cfg!(any(target_os = "linux", target_os = "android")) {
        38
    } else {
        88
    };
    e.raw_os_error() == Some(enotsock)
}

/// Whether the io error is `ENOTCONN` — on macOS/BSD (errno 38 THERE;
/// ENOTSOCK is 88) connecting to a non-socket file lands here, the same
/// "no socket there" class as ENOTSOCK (fix-round-3 — the macOS CI's
/// exchange test saw `os error 38`, which the ENOTSOCK arm — 88 on macOS —
/// did not match). Linux is excluded on purpose: there 38 is ENOTSOCK
/// ([`is_enotsock`]) and connect-to-a-file reports ECONNREFUSED (mapped by
/// kind) — this is additive macOS/BSD coverage, Linux bit-identical.
fn is_enotconn(e: &io::Error) -> bool {
    !cfg!(any(target_os = "linux", target_os = "android")) && e.raw_os_error() == Some(38)
}

/// One connection: NDJSON request lines in, response lines out, until EOF
/// or a write failure. A line that decodes to no request is answered with
/// a typed error when its `id` can be read (the bridge `error_response`
/// habit), dropped with a corelog line when it cannot (the transport's
/// unreadable-line habit).
fn handle_connection(stream: UnixStream, handler: Arc<dyn Fn(Request) -> Response + Send + Sync>) {
    let mut reader = BufReader::new(stream.try_clone().expect("cloning the connection"));
    let mut writer = stream;
    loop {
        let mut line = String::new();
        // Bounded read (fix-round-1 #5): never accumulate more than
        // MAX_LINE_BYTES for one line — a peer streaming bytes without
        // `\n` past the cap must not grow this buffer without bound.
        let read = (&mut reader)
            .take(MAX_LINE_BYTES as u64)
            .read_line(&mut line);
        match read {
            Ok(0) => break, // EOF: the client disconnected
            Ok(_) => {}
            Err(_) => break,
        }
        if line.len() == MAX_LINE_BYTES && !line.ends_with('\n') {
            // Over the cap (the read stopped at the limit with no newline):
            // a typed error answer (best effort — the truncated line
            // carries no parseable id) and the connection closes; the
            // server survives. The answer is `\n`-terminated like every
            // other line (fix-round-2 #1 — an unterminated line is EOF to
            // the crate's own clients: `request` would report the holder
            // as gone and `exchange` would misreport a LIVE holder as
            // NobodyHeld; the Windows path terminates its overflow answer
            // the same way).
            let _ = writer
                .write_all(
                    Response::err(
                        "?",
                        "?",
                        format!("the request line exceeds the {MAX_LINE_BYTES}-byte cap"),
                    )
                    .to_line()
                    .as_bytes(),
                )
                .and_then(|()| writer.write_all(b"\n"));
            break;
        }
        if line.trim_matches(['\r', '\n']).is_empty() {
            continue; // blank lines are skipped (the transport convention)
        }
        let response = match request_from_line(&line) {
            Ok(req) => handler(req),
            Err(e) => match unreadable_id(&line) {
                Some(id) => Response::err(id, "?", format!("invalid request: {e}")),
                None => {
                    crate::corelog::line(&format!(
                        "[core] server channel: dropping unreadable request line: {e}"
                    ));
                    continue;
                }
            },
        };
        if writer
            .write_all(response.to_line().as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .and_then(|()| writer.flush())
            .is_err()
        {
            break; // the client went away mid-answer
        }
    }
}

/// The `id` of a line that failed to decode as a request (for answering it
/// with a typed error), if one can be read.
fn unreadable_id(line: &str) -> Option<String> {
    crate::server::framing::parse_object_line(line)
        .ok()?
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The bind-and-place half of a take: the temporary socket is bound
/// beside `path`, the path probed (live holder → [`Placed::Held`]), and
/// the temporary renamed into place under the guard (the caller holds it).
enum Placed {
    Held,
    Placed {
        listener: UnixListener,
        identity: (u64, u64),
    },
}

fn placed(path: &Path, policy: &LockPolicy) -> Result<Placed> {
    let dir = path.parent().context("the socket path has no directory")?;
    let temp = bind_temporary(dir, path)?;
    match place_outcome(&temp, path, policy) {
        Ok(Outcome::Held) => {
            let _ = std::fs::remove_file(&temp.path);
            Ok(Placed::Held)
        }
        Ok(Outcome::Placed(identity)) => Ok(Placed::Placed {
            listener: temp.listener, // the rename moved the file; the listener serves on the same inode
            identity,
        }),
        Err(e) => {
            // Every other way out (a failure, the wait's refusal): remove
            // our own temporary file — std, unlike libuv, does not unlink
            // the name it listened on when the listener closes.
            let _ = std::fs::remove_file(&temp.path);
            Err(e)
        }
    }
}

/// What the probe + rename decided (the caller holds the guard).
enum Outcome {
    Held,
    Placed((u64, u64)), // the placed file's (dev, ino)
}

/// The probe + cleanup + rename half of [`placed`].
fn place_outcome(temp: &Temporary, path: &Path, policy: &LockPolicy) -> Result<Outcome> {
    match probe(path)? {
        Probe::Live => return Ok(Outcome::Held),
        Probe::Absent => {}
        Probe::Stale { age } => {
            if age >= policy.stale_after {
                remove_dead_file(path)?;
            } else {
                wait_out_stale(path, policy)?;
            }
        }
    }
    // Atomic into place: the path is never without a socket, and the
    // rename replaces whatever dead file the probe cleared (p4).
    std::fs::rename(&temp.path, path)
        .with_context(|| format!("renaming the temporary socket into {}", path.display()))?;
    let md = std::fs::symlink_metadata(path)
        .with_context(|| format!("stating the placed socket {}", path.display()))?;
    Ok(Outcome::Placed((md.dev(), md.ino())))
}

/// The temporary socket, bound beside `path` under a short random name
/// (p4: `.` + 9 random bytes; ours a 12-hex-digit uuid prefix — the same
/// budget, stdlib-only uniqueness; a collision just retries the bind).
struct Temporary {
    listener: UnixListener,
    path: PathBuf,
}

fn bind_temporary(dir: &Path, path: &Path) -> Result<Temporary> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(SOCKET_NAME);
    for attempt in 0..8 {
        let token = uuid::Uuid::new_v4().simple().to_string();
        // 8 hex digits: 32 bits — collisions only matter between takes
        // racing in the SAME directory (the bind retries on AlreadyExists).
        let tmp = dir.join(format!(".pi-tmp-{}-{}", &token[..8], name));
        check_socket_path_length(&tmp)?;
        match UnixListener::bind(&tmp) {
            Ok(listener) => {
                return Ok(Temporary {
                    listener,
                    path: tmp,
                })
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists && attempt < 7 => {
                // Another taker's temporary (or a leftover) — another name.
                continue;
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("binding the temporary socket {}", tmp.display()))
            }
        }
    }
    unreachable!("the loop either returns or bails")
}

/// What the connect probe says about the socket file at `path`.
enum Probe {
    /// No file there — nothing to clean up.
    Absent,
    /// A live process answers the connect — the channel is held.
    Live,
    /// The file is there but nobody listens (a killed holder's): its age.
    Stale { age: Duration },
}

fn probe(path: &Path) -> Result<Probe> {
    let md = match std::fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Probe::Absent),
        Err(e) => return Err(e).with_context(|| format!("stating {}", path.display())),
    };
    if !md.file_type().is_socket() {
        // p4: refused, not removed — "remove it if no p4 runs there".
        bail!(
            "{} is not a socket; remove it if no pi-rust server runs there",
            path.display()
        );
    }
    match UnixStream::connect(path) {
        Ok(_) => Ok(Probe::Live),
        Err(e) if e.kind() == ErrorKind::ConnectionRefused || e.kind() == ErrorKind::NotFound => {
            // Known inherited edge (fix-round-1 #11, p4 parity): on
            // macOS/BSD a LIVE holder with a FULL accept queue also refuses
            // (ECONNREFUSED), where Linux says EAGAIN (the safe take
            // failure above). ECONNREFUSED is ambiguous there — a dead file
            // or a stalled live one — and the two cannot be told apart: a
            // SIGSTOPped live server whose queue stays full past stale_wait
            // can still read as dead. Left as-is (p4 inherits it verbatim,
            // and any "ambiguous → never remove" handling would only delay
            // the removal the stale_wait deadline performs anyway, breaking
            // dead-socket cleanup for the common killed-holder case).
            let age = file_age(path).unwrap_or(Duration::ZERO);
            Ok(Probe::Stale { age })
        }
        Err(e) => Err(e).with_context(|| format!("probing the socket {}", path.display())),
    }
}

/// The file's age (its mtime against now) — `None` when it cannot be read
/// (a replacement mid-probe); a `None` age reads as dead-and-fresh and the
/// wait loop re-probes, so the fail-safe direction is the slow one.
fn file_age(path: &Path) -> Option<Duration> {
    let md = std::fs::symlink_metadata(path).ok()?;
    let modified = md.modified().ok()?;
    Some(
        std::time::SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default(),
    )
}

/// Re-probes a fresh dead-looking file until [`LockPolicy::stale_wait`]
/// (a listener that is only moments from binding answers the probe — the
/// threshold is the safety margin, the probe the signal); cleans up when
/// the deadline passes with no listener.
fn wait_out_stale(path: &Path, policy: &LockPolicy) -> Result<()> {
    let deadline = Instant::now() + policy.stale_wait;
    loop {
        std::thread::sleep(Duration::from_millis(50));
        match probe(path)? {
            Probe::Live => bail!(
                "{} is held by a live process after all — refusing to take it",
                path.display()
            ),
            Probe::Stale { age } if age >= policy.stale_after || Instant::now() >= deadline => {
                remove_dead_file(path)?;
                return Ok(());
            }
            Probe::Stale { .. } => continue, // still fresh, still dead — re-probe
            Probe::Absent => return Ok(()),  // someone else cleaned it up
        }
    }
}

fn remove_dead_file(path: &Path) -> Result<()> {
    std::fs::remove_file(path)
        .with_context(|| format!("removing the dead socket file {}", path.display()))
}

/// Removes the file at `path` only while it is still `(dev, ino)`
/// `identity` — a newer holder's file stays (the p4 release guard).
fn remove_own_file(path: &Path, identity: (u64, u64)) {
    if let Ok(md) = std::fs::symlink_metadata(path) {
        if md.dev() == identity.0 && md.ino() == identity.1 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The short-path check for the take's TEMPORARY name (the temporary is
/// longer than `server.sock`, so it can exceed the limit even when the
/// socket path itself fits — the budget the e7s1 tests pin). The
/// user-facing too-long error is [`socket_address`]'s (E7S6 — the
/// fits-or-link resolution); this one guards the bind itself.
fn check_socket_path_length(path: &Path) -> Result<()> {
    let bytes = path.as_os_str().len(); // bytes (OsStr is the encoded path)
    if bytes > MAX_SOCKET_PATH_BYTES {
        bail!(
            "the socket path {} is {bytes} bytes, longer than the {MAX_SOCKET_PATH_BYTES} this \
             system allows; use a data directory with a shorter path",
            path.display()
        );
    }
    Ok(())
}

/// The takeover threshold's margin beyond `stale_wait` (fix-round-2 #3):
/// a legitimate guard hold spans the WHOLE stale wait plus the 50 ms probe
/// cycle and the remove/rename/stat tail (~60 ms), so with a tight-margin
/// policy (`stale_wait < guard_wait ≤ stale_wait + ~60 ms`) a second
/// taker's age-based takeover could still steal the guard mid-hold — the
/// original #4 failure mode. The takeover threshold is therefore
/// `max(guard_wait, stale_wait + margin)`: a crashed holder's guard is
/// only taken over once it is older than ANY legitimate hold could be.
/// (The `guard_wait > stale_wait` validation stays — it is the policy's
/// own invariant; this margin is what the threshold applies.)
const GUARD_TAKEOVER_MARGIN: Duration = Duration::from_millis(500);

/// The take guard: a `create_new` lockfile beside the socket
/// (`.server.sock.guard`), held for the probe + the possible stale wait +
/// the rename (p4's guard, stdlib-only instead of Chord's `processLock`).
/// A crashed holder's guard is stale after [`LockPolicy::guard_wait`] and
/// is taken over; a guard held longer than that fails the take with a
/// typed error. The file carries this acquisition's unique token: the drop
/// removes only the guard that is still its own — an age-takeover guard
/// now belongs to the new holder (fix-round-1 #4).
struct TakeGuard {
    #[allow(dead_code)]
    file: File,
    path: PathBuf,
    /// This acquisition's unique token (fix-round-1 #4 — the drop guard).
    token: String,
}

impl TakeGuard {
    fn acquire(path: &Path, policy: &LockPolicy) -> Result<Self> {
        let guard_path = path.with_file_name(format!(
            ".{}.guard",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(SOCKET_NAME)
        ));
        let deadline = Instant::now() + policy.guard_wait;
        // Fix-round-2 #3: the takeover threshold clears any legitimate
        // hold — max(guard_wait, stale_wait + the margin), not
        // guard_wait alone (a tight-margin policy could otherwise be
        // age-taken over mid-hold, between its stale-wait end and its
        // guard drop — the #4 race).
        let takeover_after = policy
            .guard_wait
            .max(policy.stale_wait + GUARD_TAKEOVER_MARGIN);
        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&guard_path)
            {
                Ok(file) => {
                    let mut file = file;
                    let token = uuid::Uuid::new_v4().to_string();
                    let _ = writeln!(file, "{} {token}", std::process::id());
                    return Ok(TakeGuard {
                        file,
                        path: guard_path,
                        token,
                    });
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    if Instant::now() >= deadline {
                        bail!(
                            "the take guard of {} stayed held: another process is taking the \
                             socket",
                            path.display()
                        );
                    }
                    // A guard older than the takeover threshold is a crashed
                    // holder's — take it over (fix-round-2 #3: the threshold
                    // clears any legitimate hold, not just guard_wait).
                    if file_age(&guard_path)
                        .map(|age| age > takeover_after)
                        .unwrap_or(false)
                    {
                        let _ = std::fs::remove_file(&guard_path);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("opening the take guard {}", guard_path.display())
                    })
                }
            }
        }
    }
}

impl Drop for TakeGuard {
    fn drop(&mut self) {
        // Remove only OUR guard file: an age-takeover guard now belongs to
        // the new holder (fix-round-1 #4 — the drop used to remove whatever
        // guard file sat at the path, possibly a third taker's).
        if let Ok(content) = std::fs::read_to_string(&self.path) {
            if content.split_whitespace().nth(1) == Some(self.token.as_str()) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// A connected client of the channel: connect, request (with a deadline),
/// graceful disconnect — one connection may carry several requests (the
/// buffer persists between them, the server keeps answering until EOF).
pub struct ChannelClient {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl ChannelClient {
    /// Connects to the channel at `path` (resolving through the short
    /// link when `path` is too long to connect directly — E7S6,
    /// [`socket_address`]). The connect is a local-socket
    /// syscall (it does not block in practice — the deadline of
    /// [`ChannelClient::request`] covers the answer, p4's one-deadline
    /// shape); [`Exchange::NobodyHeld`]-class failures surface here as
    /// plain io errors (`ConnectionRefused` / `NotFound`).
    pub fn connect(path: &Path) -> Result<Self> {
        let address = socket_address(path).context("resolving the socket address")?;
        let stream = UnixStream::connect(&address)
            .with_context(|| format!("connecting to the channel at {}", path.display()))?;
        Ok(ChannelClient {
            stream,
            buf: Vec::new(),
        })
    }

    /// One request, answered within `timeout` (write + answer; a partial
    /// read never restarts the deadline — p4's one-deadline rule). The
    /// response's `id` must echo the request's (a mismatch is a typed
    /// protocol error). A holder that stays silent past the deadline fails
    /// with a "did not answer within the deadline" error (the one-shot
    /// [`exchange`] reports the same as [`Exchange::TimedOut`]).
    pub fn request(&mut self, req: &Request, timeout: Duration) -> Result<Response> {
        let deadline = Instant::now() + timeout;
        self.stream.set_write_timeout(Some(timeout))?;
        self.stream
            .write_all(req.to_line().as_bytes())
            .and_then(|()| self.stream.write_all(b"\n"))
            .and_then(|()| self.stream.flush())
            .with_context(|| format!("writing the request to {}", self.peer()))?;
        let line = self
            .read_line(deadline)
            .with_context(|| format!("reading the answer on {}", self.peer()))?
            .ok_or_else(|| {
                anyhow::anyhow!("the holder went away before answering ({})", self.peer())
            })?;
        let response = response_from_line(&line)
            .with_context(|| format!("the answer on {} is no response line", self.peer()))?;
        if response.id != req.id {
            bail!(
                "the answer on {} echoes id {:?}, not {:?} — protocol mismatch",
                self.peer(),
                response.id,
                req.id
            );
        }
        Ok(response)
    }

    /// Graceful disconnect: closes the write side (the server sees EOF and
    /// ends its loop) and the connection.
    pub fn disconnect(self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Write);
    }

    fn peer(&self) -> String {
        self.stream
            .peer_addr()
            .map(|a| format!("{a:?}"))
            .unwrap_or_else(|_| "the channel".into())
    }

    /// Reads one NDJSON line (trailing `\n`/`\r\n` stripped) within
    /// `deadline`; `Ok(None)` = EOF before any byte of the line.
    fn read_line(&mut self, deadline: Instant) -> Result<Option<String>> {
        loop {
            if let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
                if line.last() == Some(&b'\n') {
                    line.pop();
                }
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(anyhow::anyhow!(
                    "the holder did not answer within the deadline"
                ));
            }
            // Floor the slice at 1 ms (fix-round-1 #8): a sub-microsecond
            // remainder truncates to a libc `{0, 0}` timeval — and on Linux
            // `SO_RCVTIMEO {0, 0}` means INFINITE block. The loop re-checks
            // the real deadline anyway.
            self.stream
                .set_read_timeout(Some((deadline - now).max(Duration::from_millis(1))))?;
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Ok(None), // EOF
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// What a one-shot [`exchange`] gave: the answer, no holder, or a holder
/// that did not answer in time (p4's `none` / `silent` / `answered`).
#[derive(Debug)]
pub enum Exchange {
    /// The holder answered.
    Answered(Response),
    /// Nobody holds the channel (also: a holder that went away before it
    /// answered — p4's `none`).
    NobodyHeld,
    /// A holder did not answer within the timeout (p4's `silent`).
    TimedOut,
}

/// Connects to `path`, asks `req`, reads the answer within `timeout`
/// (p4's `exchange`): a channel with no holder gives
/// [`Exchange::NobodyHeld`], a holder that stays silent gives
/// [`Exchange::TimedOut`]. The connect resolves through the short link
/// when `path` is too long to bind directly (E7S6 — [`socket_address`];
/// a too-long path with no link folder fails with the typed error).
pub fn exchange(path: &Path, req: &Request, timeout: Duration) -> Result<Exchange> {
    let address = socket_address(path).context("resolving the socket address")?;
    let mut stream = match UnixStream::connect(&address) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::ConnectionRefused || e.kind() == ErrorKind::NotFound => {
            return Ok(Exchange::NobodyHeld)
        }
        Err(e) if is_enotsock(&e) => {
            // A non-socket file at the path: p4's NOBODY set includes
            // ENOTSOCK — "no socket there" (fix-round-1 #9).
            return Ok(Exchange::NobodyHeld);
        }
        Err(e) if is_enotconn(&e) => {
            // macOS/BSD report ENOTCONN (errno 38 THERE) for the same
            // non-socket path — the macOS CI's "os error 38" (fix-round-3;
            // Linux's 38 is ENOTSOCK, mapped above, and the helper excludes
            // Linux — Linux behavior unchanged).
            return Ok(Exchange::NobodyHeld);
        }
        Err(e) => return Err(e).with_context(|| format!("connecting to {}", path.display())),
    };
    let deadline = Instant::now() + timeout;
    stream.set_write_timeout(Some(timeout))?;
    match stream
        .write_all(req.to_line().as_bytes())
        .and_then(|()| stream.write_all(b"\n"))
        .and_then(|()| stream.flush())
    {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::WouldBlock => {
            // The write time-out fired: the holder is live but not draining
            // — p4's `silent`, not `none` (fix-round-1 #9: the mislabel
            // reported a stuck server as absent).
            return Ok(Exchange::TimedOut);
        }
        Err(_) => return Ok(Exchange::NobodyHeld), // the holder went away mid-write
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = buf.drain(..=pos).collect();
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let response = response_from_line(&String::from_utf8_lossy(&line))
                .with_context(|| format!("{} answered no response line", path.display()))?;
            return Ok(Exchange::Answered(response));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(Exchange::TimedOut);
        }
        // Floor the slice at 1 ms (fix-round-1 #8 — the `{0, 0}` timeval
        // means infinite block on Linux; the loop re-checks the deadline).
        stream.set_read_timeout(Some((deadline - now).max(Duration::from_millis(1))))?;
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(Exchange::NobodyHeld), // EOF: the holder went away
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
            Err(e)
                if e.kind() == ErrorKind::BrokenPipe || e.kind() == ErrorKind::ConnectionReset =>
            {
                return Ok(Exchange::NobodyHeld)
            }
            Err(e) => {
                return Err(e).with_context(|| format!("reading the answer on {}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(unix)]
    use std::os::unix::fs::FileTypeExt;

    /// The dir-name budget (fix-round-3 — the macOS CI): the take binds a
    /// temporary `.pi-tmp-<8hex>-server.sock` (28 chars + the separator =
    /// 29), the macOS budget is 103 bytes (MAX_SOCKET_PATH_BYTES) and the
    /// CI runner's TMPDIR measures 49 — so the data dir must be ≤ 25 bytes
    /// (≲24 with margin): `pi-e7s1-<tag>-<6hex>` is ≤ 22 for the short
    /// tags below (temp ≤ 100, margin ≥ 3). The 6 hex digits keep the dirs
    /// unique per run (each tag is one test); the E7S6 short link covers
    /// deep data dirs (tests/e7s6_file_layout.rs) — these tests keep the
    /// short shape (no link-folder env at this level); the temporary's
    /// typed guard stays.
    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-e7s1-{}-{}",
            tag,
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A temp dir path that is NOT created — for the tests that let a take
    /// create it (the 0700 rule applies to dirs pi-rust creates, not to
    /// pre-existing ones — `ensure_data_dir` keeps an existing mode). Same
    /// short-name shape (and budget) as [`temp_dir`].
    fn temp_dir_uncreated(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "pi-e7s1-{}-{}",
            tag,
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        ))
    }

    fn ping_handler(req: Request) -> Response {
        match req.command.as_str() {
            "ping" => Response::ok(req.id, "ping", Some(json!({"pong": req.params.get("n")}))),
            "boom" => Response::err(req.id, "boom", "the handler said no"),
            other => Response::err(req.id, other, format!("unknown command {other}")),
        }
    }

    #[test]
    fn take_places_the_socket_in_a_private_dir() {
        // NOT pre-created: the take creates the dir — and THAT is the dir
        // that gets 0700 (an existing dir keeps its mode, ensure_data_dir).
        let dir = temp_dir_uncreated("take");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("a free dir takes");
        };
        assert_eq!(channel.path(), socket_path(&dir));
        assert!(std::fs::symlink_metadata(channel.path())
            .unwrap()
            .file_type()
            .is_socket());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "the data dir is private (0700)");
        }
        // The take left nothing but the socket: no temporary, no guard.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from(SOCKET_NAME)]);
        channel.release();
        assert!(!channel.path().exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_second_take_sees_the_held_channel() {
        let dir = temp_dir("held");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("first take");
        };
        assert!(matches!(ServerChannel::take(&dir).unwrap(), Take::Held));
        // The held take left the holder's socket and nothing else behind.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from(SOCKET_NAME)]);
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dead_holders_socket_is_cleaned_up() {
        let dir = temp_dir("stale");
        let path = socket_path(&dir);
        // A killed holder's file: bound, listener dropped — the file stays,
        // nobody listens (std does not unlink on drop).
        let dead = UnixListener::bind(&path).unwrap();
        drop(dead);
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_socket());
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("the dead file is cleaned up and the take proceeds");
        };
        // The new channel is live: the probe would now answer.
        assert!(matches!(probe(&path).unwrap(), Probe::Live));
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_fresh_dead_file_is_waited_out_then_cleaned() {
        let dir = temp_dir("sw");
        let path = socket_path(&dir);
        let dead = UnixListener::bind(&path).unwrap();
        drop(dead); // age ~0 < stale_after
        let policy = LockPolicy {
            stale_after: Duration::from_secs(3600),
            stale_wait: Duration::from_millis(200),
            guard_wait: Duration::from_secs(1),
        };
        let started = Instant::now();
        let Take::Taken(channel) = ServerChannel::take_with(&dir, &policy).unwrap() else {
            panic!("the fresh dead file is waited out");
        };
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(5),
            "the wait re-probed to the stale_wait deadline ({elapsed:?})"
        );
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_non_socket_file_is_refused_not_removed() {
        let dir = temp_dir("ns");
        let path = socket_path(&dir);
        std::fs::write(&path, b"not a socket").unwrap();
        let err = ServerChannel::take(&dir).unwrap_err();
        assert!(
            format!("{err:#}").contains("not a socket"),
            "the error names the refusal: {err:#}"
        );
        assert!(path.exists(), "the file is refused, not removed");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lock_policy_enforces_guard_wait_above_stale_wait() {
        // Fix-round-1 #4: the take guard spans the WHOLE stale wait, so
        // guard_wait <= stale_wait would let a second taker's age-based
        // takeover steal the guard mid-take (two takers in probe+rename —
        // the single-instance lock broken). take_with refuses the
        // misconfiguration with a typed error.
        let dir = temp_dir("policy");
        let bad = LockPolicy {
            stale_after: Duration::ZERO,
            stale_wait: Duration::from_secs(10),
            guard_wait: Duration::from_secs(5),
        };
        let err = ServerChannel::take_with(&dir, &bad).unwrap_err();
        assert!(
            format!("{err:#}").contains("guard_wait"),
            "the error names the invariant: {err:#}"
        );
        // The valid edge (guard_wait > stale_wait) takes fine.
        let ok = LockPolicy {
            stale_after: Duration::ZERO,
            stale_wait: Duration::from_millis(10),
            guard_wait: Duration::from_millis(20),
        };
        let Take::Taken(channel) = ServerChannel::take_with(&dir, &ok).unwrap() else {
            panic!("the valid policy takes");
        };
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn guard_takeover_waits_out_the_margin_beyond_stale_wait() {
        // Fix-round-2 #3: the takeover threshold is
        // max(guard_wait, stale_wait + GUARD_TAKEOVER_MARGIN) — a guard
        // younger than ANY legitimate hold (the stale wait + the probe
        // cycle + the remove/rename tail) is NOT taken over, even under a
        // tight-margin policy (guard_wait just above stale_wait — the
        // policy the test above calls the valid edge). The valid-edge test
        // itself stays untouched: the threshold only matters with a stale
        // guard file + a concurrent taker, which that test does not create.
        let dir = temp_dir("gm");
        let guard_path = socket_path(&dir).with_file_name(".server.sock.guard");
        let policy = LockPolicy {
            stale_after: Duration::ZERO,
            stale_wait: Duration::from_millis(10),
            guard_wait: Duration::from_millis(20),
        };
        let guard = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&guard_path)
            .unwrap();
        // Aged 300 ms: older than guard_wait (20 ms), YOUNGER than the
        // threshold (10 ms + the 500 ms margin = 510 ms) — a legitimate
        // hold could still span it. The take fails (the guard_wait
        // deadline passes without a takeover) and the file SURVIVES.
        guard
            .set_modified(std::time::SystemTime::now() - Duration::from_millis(300))
            .unwrap();
        drop(guard);
        let err = ServerChannel::take_with(&dir, &policy).unwrap_err();
        assert!(
            format!("{err:#}").contains("stayed held"),
            "the young guard is not taken over: {err:#}"
        );
        assert!(guard_path.exists(), "the young guard survives the take");
        // Aged past the threshold (600 ms > 510 ms): a crashed holder's
        // guard — taken over, the take proceeds.
        let guard = std::fs::OpenOptions::new()
            .write(true)
            .open(&guard_path)
            .unwrap();
        guard
            .set_modified(std::time::SystemTime::now() - Duration::from_millis(600))
            .unwrap();
        drop(guard);
        let Take::Taken(channel) = ServerChannel::take_with(&dir, &policy).unwrap() else {
            panic!("the old guard is taken over");
        };
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn take_guard_drop_removes_only_its_own_token() {
        // Fix-round-2 #5 (matrix T-07): the drop guard — the drop removes
        // the guard file ONLY while its token still matches, so an
        // age-takeover's old holder cannot remove the NEW holder's guard
        // file. Deterministic in-module (the fields are private, `mod
        // tests` is the same module): construct TakeGuard directly, no
        // threads — the mismatch branch (the fix's actual point) AND the
        // matching twin (the normal path every take test exercises
        // indirectly).
        let dir = temp_dir("gt");
        let guard_path = socket_path(&dir).with_file_name(".server.sock.guard");
        // The mismatch: the file at the path carries a FOREIGN token (the
        // new holder's) — our drop must leave it alone.
        std::fs::write(&guard_path, b"4242 foreign-token\n").unwrap();
        let foreign = TakeGuard {
            file: std::fs::OpenOptions::new()
                .write(true)
                .open(&guard_path)
                .unwrap(),
            path: guard_path.clone(),
            token: "own-token".to_string(),
        };
        drop(foreign);
        assert!(
            guard_path.exists(),
            "a foreign-token guard survives our drop (the age-takeover case)"
        );
        // The matching twin: the file carries OUR token — the drop removes
        // it.
        std::fs::write(&guard_path, b"4242 own-token\n").unwrap();
        let own = TakeGuard {
            file: std::fs::OpenOptions::new()
                .write(true)
                .open(&guard_path)
                .unwrap(),
            path: guard_path.clone(),
            token: "own-token".to_string(),
        };
        drop(own);
        assert!(!guard_path.exists(), "our own guard is removed on drop");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn release_removes_only_its_own_file() {
        let dir = temp_dir("release");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        // A newer holder's file lands at the path — bound beside, renamed
        // over, exactly what a later take does (bind cannot land on an
        // existing path): the old holder's release must not touch it.
        let newer_path = dir.join(".pi-tmp-newer.sock");
        let newer = UnixListener::bind(&newer_path).unwrap();
        std::fs::rename(&newer_path, &path).unwrap();
        drop(newer);
        channel.release();
        assert!(
            std::fs::symlink_metadata(&path).is_ok(),
            "a newer holder's file stays"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exchange_without_a_holder_is_nobody() {
        let dir = temp_dir("nobody");
        let rep = exchange(
            &socket_path(&dir),
            &Request::new("ping", json!({})),
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(matches!(rep, Exchange::NobodyHeld));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exchange_with_a_silent_holder_times_out() {
        let dir = temp_dir("silent");
        let path = socket_path(&dir);
        let listener = UnixListener::bind(&path).unwrap();
        let holder = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // Read the request, answer nothing, hold the connection.
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            std::thread::sleep(Duration::from_millis(800));
        });
        let rep = exchange(
            &path,
            &Request::new("ping", json!({})),
            Duration::from_millis(150),
        )
        .unwrap();
        assert!(matches!(rep, Exchange::TimedOut));
        holder.join().unwrap();
        std::fs::remove_file(&path).ok();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exchange_at_a_non_socket_file_is_nobody() {
        // Fix-round-1 #9: a regular file at the socket path is "no socket
        // there" (p4's NOBODY set includes ENOTSOCK) — not a hard error.
        // Linux reports ECONNREFUSED (mapped by kind); macOS/BSD report
        // ENOTSOCK (88) or ENOTCONN (38 — the macOS CI's "os error 38",
        // fix-round-3) — all mapped: the assertion holds on every platform.
        let dir = temp_dir("nsx");
        let path = socket_path(&dir);
        std::fs::write(&path, b"not a socket").unwrap();
        let rep = exchange(
            &path,
            &Request::new("ping", json!({})),
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(matches!(rep, Exchange::NobodyHeld));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_line_past_the_cap_closes_the_connection_and_the_server_survives() {
        // Fix-round-1 #5 (both platforms): a peer streaming bytes without
        // `\n` past MAX_LINE_BYTES gets a typed error answer and its
        // connection closed — unbounded accumulation could OOM the server.
        //
        // The payload is EXACTLY the cap (a line that runs to the cap with
        // no newline IS over the cap — it can only continue): the server's
        // bounded read stops at the cap, so nothing is left unread when it
        // closes — a clean close whose answer the client deterministically
        // reads. (A payload PAST the cap would leave the over-cap bytes
        // unread in the kernel queue at the server's close — an
        // ECONNRESET can overtake the best-effort answer — so the past-cap
        // shape is asserted on the Windows side, where the pipe has no
        // such reset.)
        let dir = temp_dir("lcap");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        std::thread::scope(|s| {
            s.spawn(|| channel.serve(ping_handler).expect("serve"));
            let mut stream = UnixStream::connect(&path).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let payload = vec![b'x'; MAX_LINE_BYTES];
            let _ = stream.write_all(&payload);
            // The typed error answer arrives before the (clean) close.
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("cap"), "the overflow is answered: {line}");
            // Fix-round-2 #1: the answer is NDJSON-TERMINATED — an
            // unterminated line only surfaces at EOF to a raw reader; the
            // crate's own clients (read_line/exchange) need the `\n` to
            // see a typed error instead of "the holder went away".
            assert!(
                line.ends_with('\n'),
                "the cap answer is terminated: {line:?}"
            );
            // The server survived: a fresh client is served.
            match exchange(
                &path,
                &Request::new("ping", json!({})),
                Duration::from_secs(5),
            )
            .unwrap()
            {
                Exchange::Answered(r) => assert!(r.success),
                other => panic!("the server must survive the over-cap line: {other:?}"),
            }
            channel.stop();
        });
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn serve_answers_requests_over_a_real_socket() {
        let dir = temp_dir("serve");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        // Scoped thread: the channel stays borrowable for `stop()`.
        std::thread::scope(|s| {
            s.spawn(|| channel.serve(ping_handler).expect("serve"));
            // One connection, several requests (the connection persists).
            let mut client = ChannelClient::connect(&path).unwrap();
            let r = client
                .request(
                    &Request::new("ping", json!({"n": 41})),
                    Duration::from_secs(5),
                )
                .unwrap();
            assert!(r.success);
            assert_eq!(r.command, "ping");
            assert_eq!(r.data, Some(json!({"pong": 41})));
            let r2 = client
                .request(&Request::new("boom", json!({})), Duration::from_secs(5))
                .unwrap();
            assert!(!r2.success);
            assert_eq!(r2.error.as_deref(), Some("the handler said no"));
            client.disconnect();
            // The one-shot exchange shape, and an unknown command's typed
            // error answer.
            match exchange(
                &path,
                &Request::new("nope", json!({})),
                Duration::from_secs(5),
            )
            .unwrap()
            {
                Exchange::Answered(r) => {
                    assert!(!r.success);
                    assert!(r.error.unwrap().contains("unknown command"));
                }
                other => panic!("expected an answer, got {other:?}"),
            }
            channel.stop();
        });
        // After stop: the socket is still the holder's until release — and
        // a fresh exchange finds nobody listening (the loop ended).
        match exchange(
            &path,
            &Request::new("ping", json!({})),
            Duration::from_millis(300),
        )
        .unwrap()
        {
            Exchange::NobodyHeld | Exchange::TimedOut => {} // nobody answers anymore
            other => panic!("the stopped server must not answer: {other:?}"),
        }
        channel.release();
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_malformed_line_with_an_id_gets_a_typed_error_and_the_connection_survives() {
        let dir = temp_dir("badline");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        std::thread::scope(|s| {
            s.spawn(|| channel.serve(ping_handler).expect("serve"));
            let mut stream = UnixStream::connect(&path).unwrap();
            // Valid JSON with a readable id but no valid request shape
            // (no `type`) → a typed error answer ...
            stream
                .write_all(b"{\"id\":\"bad-1\",\"params\":{}}\n")
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["id"], json!("bad-1"));
            assert_eq!(v["success"], json!(false));
            assert!(v["error"].as_str().unwrap().contains("invalid request"));
            // ... and the connection survives: the next good request is answered.
            stream
                .write_all(b"{\"id\":\"good-1\",\"type\":\"ping\",\"params\":{\"n\":7}}\n")
                .unwrap();
            let mut line2 = String::new();
            reader.read_line(&mut line2).unwrap();
            let v2: serde_json::Value = serde_json::from_str(&line2).unwrap();
            assert_eq!(v2["id"], json!("good-1"));
            assert_eq!(v2["success"], json!(true));
            // Unparseable garbage WITHOUT an id → dropped with a corelog
            // line (the transport's unreadable-line habit), no answer,
            // connection alive.
            stream.write_all(b"total garbage\n").unwrap();
            stream
                .write_all(b"{\"id\":\"good-2\",\"type\":\"ping\",\"params\":{}}\n")
                .unwrap();
            let mut line3 = String::new();
            reader.read_line(&mut line3).unwrap();
            let v3: serde_json::Value = serde_json::from_str(&line3).unwrap();
            assert_eq!(v3["id"], json!("good-2"));
            channel.stop();
        });
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
