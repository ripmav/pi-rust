//! The private channel on Windows: a **named pipe** — the p4
//! `local-pipe.ts` pattern, rust-native through `windows-sys` (the one
//! expected new dependency of E7S1, flagged: named pipes have no std
//! binding; the dep is a Windows-only target — Linux/macOS never compile
//! it).
//!
//! **The pipe's name is its lock** (p4, verbatim): `\\.\pipe\pi-rust-
//! server-<32 hex of the SHA-256 of the lowercased socket path>` — the
//! first listener holds it (a `CreateNamedPipeW` with
//! `FILE_FLAG_FIRST_PIPE_INSTANCE`, libuv's `uv_pipe_bind` mechanism: a
//! taken name fails `ERROR_ACCESS_DENIED` → [`Take::Held`]), and the
//! kernel frees the name when the process exits — **nothing is stale and
//! no take guard is needed** (the POSIX side's probe/stale machinery has
//! no Windows counterpart; [`LockPolicy`] exists only for API parity).
//!
//! **Key proof deferred (documented deviation):** p4's holder writes a key
//! into the data dir and proves it to clients (HMAC nonce), because a
//! pipe's machine-wide name can be taken by *another user* while nobody
//! holds it — a squatter could then receive the requests. pi-rust's
//! E7S1 trust model is the OS user via the private dir / the pipe's
//! default ACL; a name squat blocks the start (a DoS, as p4's UI port
//! allows on every system) but the proof — which would let the client
//! *reject* a squatter's answers — is a hardening follow-up (recorded
//! here and in the implementer report; not an E7S6 scope item). Until
//! then a squatted name is reported as [`Take::Held`] (p4 reports the
//! same).
//!
//! **Serving:** a **handle pool** — [`PIPE_POOL_INSTANCES`] pipe instances
//! on one name (the libuv/p4 shape; the B2 experiment verified it on
//! windows-latest): one accept thread per instance, each waiting for a
//! client (blocking [`ConnectNamedPipe`]) and serving it inline — up to
//! [`PIPE_POOL_INSTANCES`] clients concurrently; a client past the pool
//! waits `ERROR_PIPE_BUSY` (its connect/exchange retry covers the wait).
//! POSIX is unbounded (a thread per connection); the bound is the
//! synchronous scaffolding's — the unbounded shape is overlapped IO +
//! IOCP, the documented upgrade path. [`ServerChannel::stop`] sets the
//! stop flag, cancels the pending IO on every instance (`CancelIoEx`,
//! re-issued across the wake retries) and wakes waiting accepts with
//! client connects (bounded by the pool size + the 2 s deadline). The
//! 250 ms slice time-out stays as a harmless fallback — the #277 finding:
//! a blocked read does NOT wake on it, so the stop path, not the slice,
//! carries the deadline. An in-flight connection ends with its IO cancel
//! or the stop re-check.
//!
//! **Bounded lines:** a request line longer than
//! [`MAX_LINE_BYTES`](crate::server::MAX_LINE_BYTES) (1 MiB) is answered
//! with a typed error and the connection closed — a peer streaming bytes
//! without `\n` cannot grow the handler's buffer without bound
//! (fix-round-1 #5). A panicking handler is caught per request (the POSIX
//! side isolates per connection thread; this one serves synchronously —
//! fix-round-1 #7).
//!
//! **Trust:** the data dir is private to the user's profile; the pipe's
//! default ACL lets the owner's processes connect — no token travels
//! (the p4 trust model). The short-path caveat does NOT apply — and the
//! E7S6 socket short-path symlink is a DOCUMENTED NO-OP here: a pipe's
//! name is a fixed-length hash of the socket path, so no `sun_path`
//! limit exists and no link is needed (`src/server/shortlink.rs` is
//! POSIX-only; the Windows e2e asserts the deep-dir case works
//! directly).

use anyhow::{bail, Context, Result};
use std::ffi::c_void;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BROKEN_PIPE,
    ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_SEM_TIMEOUT, ERROR_TIMEOUT, GENERIC_READ,
    GENERIC_WRITE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::server::framing::{request_from_line, Response};
use crate::server::{ensure_data_dir, socket_path, MAX_LINE_BYTES};

type PipeHandle = windows_sys::Win32::Foundation::HANDLE;

/// The instance pool size (`nMaxInstances`): up to this many clients are
/// served concurrently (one pipe instance each); a client past the pool
/// waits `ERROR_PIPE_BUSY` (the connect/exchange retries cover it). POSIX
/// has no such bound (a thread per connection); the bound is the
/// synchronous scaffolding's — raising it to unbounded needs overlapped IO
/// + IOCP (libuv's shape), the documented upgrade path. The B2 experiment
/// verified the pool mechanics on windows-latest (2 simultaneous clients
/// on 2 instances of one name).
const PIPE_POOL_INSTANCES: usize = 8;

/// The outcome of taking the channel: [`Take::Taken`] (this process holds
/// it) or [`Take::Held`] (another process holds the pipe's name — p4:
/// "any process holds the pipe's name"; the key proof that would tell
/// this Pi's holder from a squatter is a deferred follow-up, see the
/// module docs).
#[derive(Debug)]
pub enum Take {
    /// This process took the channel; [`ServerChannel::release`] (or the
    /// drop) frees the pipe's name with the handle.
    Taken(ServerChannel),
    /// Another process holds the pipe's name.
    Held,
}

/// API parity with the POSIX side — **unused on Windows**: the pipe's name
/// is kernel-owned and freed at process exit, so there is nothing stale to
/// clean up and no take guard to wait for (the p4 comment, verbatim).
#[derive(Debug, Clone)]
pub struct LockPolicy {
    /// Unused on Windows (see the struct docs).
    pub stale_after: Duration,
    /// Unused on Windows (see the struct docs).
    pub stale_wait: Duration,
    /// Unused on Windows (see the struct docs).
    pub guard_wait: Duration,
}

impl Default for LockPolicy {
    fn default() -> Self {
        LockPolicy {
            stale_after: Duration::from_secs(1),
            stale_wait: Duration::from_secs(5),
            guard_wait: Duration::from_secs(10),
        }
    }
}

/// The serve-thread registry (review round 1, BUG 1): `(serving, handles)`
/// — `serving` marks a [`ServerChannel::serve`] in progress (a concurrent
/// [`release`](ServerChannel::release) waits for it instead of closing
/// handles under its threads), `handles` are the accept threads'
/// [`std::thread::JoinHandle`]s — drained exactly once (the `Mutex` makes
/// the hand-off single) and joined by serve()'s end OR by release()
/// BEFORE the handles close: a live accept thread must never see a closed
/// (and possibly reused) handle value.
type ServeRegistry = (bool, Vec<std::thread::JoinHandle<()>>);

/// The held channel: the pool of listening pipe instances, the logical
/// socket path (the name's hash input — API parity with POSIX), the wide
/// pipe name (the stop wake-up reconnects through it) and the stop flag.
/// The handles are [`AtomicPtr`]s so the channel is `Sync` (the serve
/// threads run on other threads) and [`ServerChannel::release`] can take
/// each exactly once (fix-round-1 #3 — a double `CloseHandle` on a reused
/// value).
#[derive(Debug)]
pub struct ServerChannel {
    instances: Vec<AtomicPtr<c_void>>,
    path: PathBuf,
    wname: Vec<u16>,
    stop: Arc<AtomicBool>,
    serve: Mutex<ServeRegistry>,
    serve_done: Condvar,
}

/// Review round 1, BUG 1 (the serve side): marks a
/// [`ServerChannel::serve`] in progress so a concurrent
/// [`release`](ServerChannel::release) waits for the serve's threads
/// instead of closing handles under them. The flag clears on EVERY exit
/// path (return or unwind — Drop) and wakes a waiting release.
struct ServingGuard<'a> {
    serve: &'a Mutex<ServeRegistry>,
    done: &'a Condvar,
}

impl<'a> ServingGuard<'a> {
    fn new(serve: &'a Mutex<ServeRegistry>, done: &'a Condvar) -> Self {
        serve.lock().unwrap_or_else(|e| e.into_inner()).0 = true;
        Self { serve, done }
    }
}

impl Drop for ServingGuard<'_> {
    fn drop(&mut self) {
        let mut registry = self.serve.lock().unwrap_or_else(|e| e.into_inner());
        registry.0 = false;
        self.done.notify_all();
    }
}

impl ServerChannel {
    /// Takes the channel for `data_dir` (creating the dir privately) under
    /// the default [`LockPolicy`] (unused on Windows — see there).
    pub fn take(data_dir: &Path) -> Result<Take> {
        Self::take_with(data_dir, &LockPolicy::default())
    }

    /// Takes the channel for `data_dir` under `policy` (unused on Windows:
    /// the pipe's name is its own lock — see the module docs).
    pub fn take_with(data_dir: &Path, _policy: &LockPolicy) -> Result<Take> {
        ensure_data_dir(data_dir).context("creating the server data dir")?;
        let path = socket_path(data_dir);
        let name = pipe_name_of(&path);
        let wname = wide(&name);
        // libuv's `uv_pipe_bind`: the FIRST instance with
        // FILE_FLAG_FIRST_PIPE_INSTANCE — a taken name fails
        // ERROR_ACCESS_DENIED (→ Held); the pool's remaining instances are
        // plain CreateNamedPipeW calls on the same name (the B2 experiment
        // verified the shape on windows-latest). Byte mode + wait (the NDJSON
        // framing is manual, as on POSIX); libuv's buffer sizes; the 250 ms
        // slice time-out stays as a harmless fallback (the #277 finding: a
        // blocked read does NOT wake on it — the stop path carries the
        // deadline).
        let mut instances: Vec<AtomicPtr<c_void>> = Vec::with_capacity(PIPE_POOL_INSTANCES);
        for i in 0..PIPE_POOL_INSTANCES {
            let flags = PIPE_ACCESS_DUPLEX
                | if i == 0 {
                    FILE_FLAG_FIRST_PIPE_INSTANCE
                } else {
                    0
                };
            let pipe = unsafe {
                CreateNamedPipeW(
                    wname.as_ptr(),
                    flags,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_POOL_INSTANCES as u32, // the pool
                    65536,
                    65536,
                    250,
                    ptr::null(),
                )
            };
            if pipe == INVALID_HANDLE_VALUE {
                // Capture the Win32 error NOW (review round 1, BUG 3): the
                // close loop below runs Win32 calls (CancelIoEx/CloseHandle)
                // that CLOBBER the thread's last-error — reading it after
                // would report the wrong code.
                let err = last_error();
                // A partial pool would still hold the name — close what
                // was created, then report.
                for inst in &instances {
                    close_instance(inst);
                }
                if i == 0 {
                    // The name-taken signal (libuv maps ACCESS_DENIED →
                    // EADDRINUSE = "held"; BUSY/ALREADY_EXISTS are the
                    // same family — a generous mapping fails safe: a
                    // squatted name blocks the start, it never takes a
                    // wrong channel).
                    return match err {
                        ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY | ERROR_ALREADY_EXISTS => {
                            Ok(Take::Held)
                        }
                        err => bail!(
                            "creating the first instance of the pipe {name} failed (Win32 error {err})"
                        ),
                    };
                }
                bail!("creating pool instance {i} of the pipe {name} failed (Win32 error {err})");
            }
            instances.push(AtomicPtr::new(pipe));
        }
        Ok(Take::Taken(ServerChannel {
            instances,
            path,
            wname,
            stop: Arc::new(AtomicBool::new(false)),
            serve: Mutex::new((false, Vec::new())),
            serve_done: Condvar::new(),
        }))
    }

    /// The channel's logical socket path (`<data-dir>/server.sock` — the
    /// pipe name's hash input; the wire endpoint is the pipe name).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The pipe's name (`\\.\pipe\pi-rust-server-<hash>`).
    pub fn pipe_name(&self) -> String {
        String::from_utf16_lossy(
            &self.wname[..self
                .wname
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(self.wname.len())],
        )
    }

    /// The serve loop: one accept thread per pool instance — each waits
    /// for a client ([`ConnectNamedPipe`], blocking), serves the connection
    /// inline (one at a time per instance — up to [`PIPE_POOL_INSTANCES`]
    /// concurrent clients), waits again; ends on [`ServerChannel::stop`].
    /// A thread's fatal accept error is logged and ends THAT instance's
    /// loop — the pool keeps serving on the rest (fix-round-1 #1's shape
    /// raised from the connection to the instance).
    /// serve() must not be called concurrently — the registry is
    /// single-serve-shaped (a concurrent second serve's handles could be
    /// drained by the first's join; handle-safe, undefined semantics).
    pub fn serve<F>(&self, handler: F) -> io::Result<()>
    where
        F: Fn(crate::server::Request) -> Response + Send + Sync + 'static,
    {
        let handler: Arc<dyn Fn(crate::server::Request) -> Response + Send + Sync> =
            Arc::new(handler);
        // Win32 handles are process-wide integers — safe across threads —
        // but the raw `*mut c_void` is not `Send`. Cross the boundary as an
        // `isize` (the B2 experiment's shape): a `Send` newtype around the
        // field would not help, because Rust 2021 disjoint capture grabs
        // the bare field the closure touches, not the wrapper it lives in.
        let handles: Vec<isize> = self
            .instances
            .iter()
            .map(|inst| inst.load(Ordering::SeqCst) as isize)
            .collect();
        // Review round 1, BUG 1: register the serve as in-progress BEFORE
        // spawning — a concurrent release() waits for the flag instead of
        // closing handles under these threads. The guard clears it on
        // every exit path (return or unwind).
        let _serving = ServingGuard::new(&self.serve, &self.serve_done);
        let mut threads = Vec::with_capacity(handles.len());
        for handle in handles {
            let handler = Arc::clone(&handler);
            let stop = Arc::clone(&self.stop);
            threads.push(std::thread::spawn(move || {
                accept_loop(handle as *mut c_void, &handler, &stop)
            }));
        }
        // Hand the JoinHandles to the channel (review round 1, BUG 1): a
        // concurrent release() may drain and join them instead — it waits
        // for `serving`, so this serve's own join below normally finds
        // them; the empty drain is the tolerated race.
        self.serve
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .extend(threads);
        // Join: drain under the mutex, join OUTSIDE it (the accept threads
        // never touch the mutex — no deadlock). Every handle is joined
        // exactly once; a panicked accept thread fails the serve, but the
        // rest are still joined — no thread outlives release().
        let mine: Vec<std::thread::JoinHandle<()>> = {
            let mut registry = self.serve.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut registry.1)
        };
        let mut panicked = false;
        for thread in mine {
            if thread.join().is_err() {
                panicked = true;
            }
        }
        if panicked {
            return Err(io::Error::other("a server channel accept thread panicked"));
        }
        Ok(())
    }

    /// Ends [`ServerChannel::serve`] (idempotent): sets the stop flag,
    /// cancels the pending IO on EVERY pool instance ([`CancelIoEx`] — a
    /// blocked accept OR an in-flight connection's read/write), then wakes
    /// accepts waiting in `ConnectNamedPipe` with client connects (the race
    /// the cancel alone cannot close — the cancel is re-issued on every
    /// busy retry to catch IO posted between the loop's calls). Each wake
    /// connects one instance; the loop is bounded by the pool size and the
    /// 2 s deadline. The wake's errors mean no instance is waiting — fine.
    /// A FINAL cancel sweeps the residual (review round 1, BUG 2): a
    /// connection whose handler ran past the wake window may post a
    /// blocking read after the first cancels — serve_connection's pre-read
    /// stop re-check catches the flag, and this sweep catches a post
    /// racing that re-check. Full airtightness remains the overlapped-
    /// IO/IOCP upgrade path.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.cancel_pending_io();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut woken = 0usize;
        while woken < PIPE_POOL_INSTANCES {
            let h = unsafe {
                CreateFileW(
                    self.wname.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    0,
                    ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(h) };
                woken += 1;
                continue;
            }
            let err = last_error();
            if err == ERROR_PIPE_BUSY && Instant::now() < deadline {
                // Re-issue the cancel each round: IO posted AFTER the first
                // cancel is caught here (fix-round-1 #2).
                self.cancel_pending_io();
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            break; // nothing waiting (or the instances are mid-serve — the cancel/stop re-check ends them)
        }
        // The final sweep (review round 1, BUG 2): cancel whatever is
        // pending NOW — a blocking read posted after the loop's cancels
        // (a handler that ran past the wake window, racing
        // serve_connection's pre-read stop re-check) is caught here
        // instead of hanging the accept thread past stop().
        self.cancel_pending_io();
    }

    /// `CancelIoEx` on every live pool instance (the stop/release path — a
    /// blocked accept or an in-flight connection's IO).
    fn cancel_pending_io(&self) {
        for inst in &self.instances {
            let h = inst.load(Ordering::SeqCst);
            if h != INVALID_HANDLE_VALUE {
                unsafe { CancelIoEx(h, ptr::null()) };
            }
        }
    }

    /// Frees the pipe's name with the handles (the kernel does the rest —
    /// there is no file to unlink, p4). **Genuinely idempotent** (the
    /// POSIX side's dev+ino guard, fix-round-1 #3): every handle is swapped
    /// out exactly once, so a second [`release`] — or the [`Drop`] — never
    /// runs a second `CloseHandle` on a value another live handle may have
    /// reused.
    ///
    /// Review round 1, BUG 1: release also STOPS and JOINS the serve
    /// threads before closing — a live accept thread must never see a
    /// closed (and possibly reused) handle value (the handle-reuse
    /// use-after-free: a `WriteFile` on a reused value writes into an
    /// unrelated object). It stops (the full stop shape — flag + cancels
    /// + wakes), waits for any [`serve`](Self::serve) in progress (whose
    /// threads exit on the stop; the `serving` flag makes the wait safe
    /// even before serve stores its handles), drains + joins any handles
    /// left, then swap-and-closes. **A never-returning handler would wedge
    /// release** — the same exposure serve()'s own join already has (the
    /// synchronous scaffolding's documented bound).
    pub fn release(&self) {
        self.stop();
        // Wait for any serve() in progress to finish joining (its threads
        // exit on the stop above), then drain + join anything it left (a
        // serve that ended abnormally). Drain under the mutex, join
        // outside it — the accept threads never take the mutex (no
        // deadlock). The no-serve-yet path finds nothing (idempotent).
        {
            let mut registry = self.serve.lock().unwrap_or_else(|e| e.into_inner());
            while registry.0 {
                registry = self
                    .serve_done
                    .wait(registry)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
        let handles: Vec<std::thread::JoinHandle<()>> = self
            .serve
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .drain(..)
            .collect();
        for handle in handles {
            let _ = handle.join();
        }
        for inst in &self.instances {
            close_instance(inst);
        }
    }
}

impl Drop for ServerChannel {
    fn drop(&mut self) {
        self.release();
    }
}

/// One instance's accept loop: wait for a client (blocking
/// [`ConnectNamedPipe`]), serve the connection inline, wait again; ends on
/// [`ServerChannel::stop`] or a fatal accept error (logged — the pool's
/// other instances keep serving).
fn accept_loop(
    pipe: PipeHandle,
    handler: &Arc<dyn Fn(crate::server::Request) -> Response + Send + Sync>,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::SeqCst) {
        let ok = unsafe { ConnectNamedPipe(pipe, ptr::null_mut()) };
        if ok == 0 {
            let err = last_error();
            if err == ERROR_OPERATION_ABORTED && stop.load(Ordering::SeqCst) {
                break; // stopped while waiting (the cancel landed)
            }
            if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                continue; // a client vanished mid-connect — keep waiting
            }
            if err != ERROR_PIPE_CONNECTED {
                crate::corelog::line(&format!(
                    "[core] server channel: an instance's accept loop ended with an error: {} (Win32 error {err})",
                    io::Error::from_raw_os_error(err as i32)
                ));
                return;
            }
            // ERROR_PIPE_CONNECTED (535): a client reached the pipe before
            // ConnectNamedPipe ran — the spawn-then-connect race in the
            // tests, and any real client that arrives first. The instance
            // IS connected; fall through and serve it. Treating this
            // "already connected" report as fatal ended the whole serve
            // loop — the #277 Windows hang.
        }
        if stop.load(Ordering::SeqCst) {
            // The wake-up connection (stop()'s reconnect): never answered.
            unsafe { DisconnectNamedPipe(pipe) };
            break;
        }
        let served = serve_connection(pipe, handler, stop);
        unsafe { DisconnectNamedPipe(pipe) };
        if let Err(e) = served {
            // One connection's failure must not end the instance's loop
            // (fix-round-1 #1): log it and keep serving.
            crate::corelog::line(&format!(
                "[core] server channel: connection ended with an error: {e}"
            ));
        }
    }
}

/// One connection, served to completion: NDJSON request lines in (a
/// `ReadFile` chunk may hold several lines or half of one), response lines
/// out, until the client closes (`ERROR_BROKEN_PIPE`/`ERROR_NO_DATA` — on
/// either side, read or write), [`ServerChannel::stop`] lands (the IO
/// cancel or the slice's stop re-check) or a request line grows past
/// [`MAX_LINE_BYTES`] (typed error answer, connection closed —
/// fix-round-1 #5). A panicking handler is caught per request
/// (fix-round-1 #7).
fn serve_connection(
    pipe: PipeHandle,
    handler: &Arc<dyn Fn(crate::server::Request) -> Response + Send + Sync>,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(()); // stop() ends in-flight connections too
        }
        // Answer every complete line buffered so far.
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line).into_owned();
            let line = line.trim_end_matches(['\r', '\n']).to_string();
            if line.is_empty() {
                continue; // blank lines are skipped (the transport convention)
            }
            let response = match request_from_line(&line) {
                Ok(req) => {
                    // A panicking command costs this request only (the
                    // POSIX side isolates per connection thread; this one
                    // serves synchronously — fix-round-1 #7).
                    let (id, command) = (req.id.clone(), req.command.clone());
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(req))) {
                        Ok(response) => response,
                        Err(_) => {
                            crate::corelog::line(&format!(
                                "[core] server channel: handler panicked on request {id}"
                            ));
                            Response::err(id, command, "the command handler failed (panic)")
                        }
                    }
                }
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
            write_or_end(pipe, &response, stop)?;
        }
        // Review round 1, BUG 2: re-check stop immediately BEFORE posting
        // the blocking read — the loop-top check ran BEFORE the handlers;
        // a handler running past stop()'s 2 s wake window would otherwise
        // post a ReadFile no cancel ever touches (the #277 hang class, one
        // layer down). A flag landing between THIS check and the post is
        // caught by stop()'s final cancel (the live client keeps the
        // instance BUSY, so the retry cancels reach it too).
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut got = 0u32;
        let ok = unsafe {
            ReadFile(
                pipe,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut got,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = last_error();
            if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                return Ok(()); // the client closed
            }
            if err == ERROR_OPERATION_ABORTED {
                return Ok(()); // stop()'s cancel ended the connection
            }
            if err == ERROR_TIMEOUT || err == ERROR_SEM_TIMEOUT {
                // The instance's slice ran out (fix-round-1 #2/#6): re-check
                // stop — a blocked read no longer hides the flag — and keep
                // serving otherwise.
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                continue;
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        if got == 0 {
            return Ok(());
        }
        if buf.len() + got as usize > MAX_LINE_BYTES {
            // Fix-round-1 #5: a peer streaming bytes without `\n` past the
            // cap — a typed error answer (best effort; the over-cap line
            // carries no parseable id) and the connection closes, the
            // server survives.
            let _ = write_all(
                pipe,
                format!(
                    "{}\n",
                    Response::err(
                        "?",
                        "?",
                        format!("the request line exceeds the {MAX_LINE_BYTES}-byte cap")
                    )
                    .to_line()
                )
                .as_bytes(),
            );
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..got as usize]);
    }
}

/// Writes one response line; a client-gone error (fix-round-1 #1) or a
/// stop is a normal connection end; a write time-out ends the connection —
/// the POSIX side breaks on a write failure the same way (fix-round-1 #6).
/// (Review round 1, observation 1: the #277 finding proved the 250 ms slice
/// time-out does NOT wake blocked READS on windows-latest; writes were
/// never verified — on Windows the time-out branch is a best-effort
/// fallback, the stop path carries the deadline.)
fn write_or_end(pipe: PipeHandle, response: &Response, stop: &AtomicBool) -> io::Result<()> {
    match write_all(pipe, format!("{}\n", response.to_line()).as_bytes()) {
        Ok(()) => Ok(()),
        Err(e) => {
            if is_client_gone(&e) {
                return Ok(());
            }
            let timed_out = e.raw_os_error() == Some(ERROR_TIMEOUT as i32)
                || e.raw_os_error() == Some(ERROR_SEM_TIMEOUT as i32);
            if timed_out {
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                crate::corelog::line(&format!(
                    "[core] server channel: ending a connection whose client stopped draining: {e}"
                ));
                return Ok(());
            }
            Err(e)
        }
    }
}

/// Whether an io error is the "client is gone" / stop-cancel family — the
/// normal connection end on the WRITE path, mirroring the read path's
/// handling of the same Win32 errors (fix-round-1 #1).
fn is_client_gone(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(c) if c == ERROR_BROKEN_PIPE as i32
            || c == ERROR_NO_DATA as i32
            || c == ERROR_OPERATION_ABORTED as i32
    )
}

/// The `id` of a line that failed to decode as a request (for answering it
/// with a typed error), if one can be read — the POSIX side's habit.
fn unreadable_id(line: &str) -> Option<String> {
    crate::server::framing::parse_object_line(line)
        .ok()?
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Writes every byte (a byte-mode pipe may write partially).
fn write_all(pipe: PipeHandle, bytes: &[u8]) -> io::Result<()> {
    let mut written = 0usize;
    while written < bytes.len() {
        let mut n = 0u32;
        let ok = unsafe {
            WriteFile(
                pipe,
                bytes[written..].as_ptr(),
                (bytes.len() - written).min(u32::MAX as usize) as u32,
                &mut n,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::from_raw_os_error(last_error() as i32));
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "the pipe wrote no bytes",
            ));
        }
        written += n as usize;
    }
    Ok(())
}

/// A connected client of the channel: connect, request (with a deadline),
/// graceful disconnect (closing the handle — a pipe has no FIN; the
/// server's read fails `ERROR_BROKEN_PIPE` and the connection ends).
pub struct ChannelClient {
    pipe: PipeHandle,
    buf: Vec<u8>,
}

impl ChannelClient {
    /// Connects to the channel at `path` (its pipe name). A pipe whose
    /// instances are all busy is waited for (`ERROR_PIPE_BUSY` → retry,
    /// bounded); no pipe there is a plain io error (`NotFound` —
    /// [`exchange`] maps it to [`Exchange::NobodyHeld`]).
    pub fn connect(path: &Path) -> Result<Self> {
        let name = pipe_name_of(path);
        let wname = wide(&name);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let pipe = unsafe {
                CreateFileW(
                    wname.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    ptr::null_mut(),
                )
            };
            if pipe != INVALID_HANDLE_VALUE {
                return Ok(ChannelClient {
                    pipe,
                    buf: Vec::new(),
                });
            }
            let err = last_error();
            if err == ERROR_PIPE_BUSY && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            let kind = if err == ERROR_FILE_NOT_FOUND {
                io::ErrorKind::NotFound
            } else {
                io::ErrorKind::Other
            };
            return Err(io::Error::new(
                kind,
                format!("connecting to the pipe {name} (Win32 error {err})"),
            )
            .into());
        }
    }

    /// One request, answered within `timeout` (write + answer; the pipe's
    /// slice time-outs re-enter the deadline loop — p4's one-deadline
    /// rule). The response's `id` must echo the request's. A holder that
    /// stays silent past the deadline fails with a "did not answer within
    /// the deadline" error.
    pub fn request(&mut self, req: &crate::server::Request, timeout: Duration) -> Result<Response> {
        let deadline = Instant::now() + timeout;
        write_line(
            self.pipe,
            format!("{}\n", req.to_line()).as_bytes(),
            deadline,
        )
        .context("writing the request to the pipe")?;
        let line = self
            .read_line(deadline)
            .context("reading the answer on the pipe")?
            .ok_or_else(|| anyhow::anyhow!("the holder went away before answering"))?;
        let response = crate::server::framing::response_from_line(&line)
            .context("the answer is no response line")?;
        if response.id != req.id {
            bail!(
                "the answer echoes id {:?}, not {:?} — protocol mismatch",
                response.id,
                req.id
            );
        }
        Ok(response)
    }

    /// Graceful disconnect: closes the handle (the server's pending read
    /// fails `ERROR_BROKEN_PIPE` and the connection ends). The handle is
    /// swapped out, so [`Drop`] never closes it a second time.
    pub fn disconnect(mut self) {
        unsafe { CloseHandle(self.pipe) };
        self.pipe = INVALID_HANDLE_VALUE;
    }

    /// Reads one NDJSON line within `deadline`; `Ok(None)` = EOF before
    /// any byte of the line.
    ///
    /// Overlapped IO (fix for #277): a blocking `ReadFile` on a named pipe
    /// does NOT wake on the old 250 ms slice time-out on `windows-latest`
    /// (the slice assumption was never validated on a host — it is false),
    /// so the deadline was never re-checked and a silent holder hung the
    /// read forever. Each read now runs as an overlapped operation waited
    /// on with the real deadline; a time-out cancels the IO (`CancelIoEx`)
    /// and lets the cancellation land before the handle is reused.
    fn read_line(&mut self, deadline: Instant) -> Result<Option<String>> {
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let mut chunk = [0u8; 4096];
        let outcome = loop {
            if let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
                if line.last() == Some(&b'\n') {
                    line.pop();
                }
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                break Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            if Instant::now() >= deadline {
                break Err(anyhow::anyhow!(
                    "the holder did not answer within the deadline"
                ));
            }
            let mut got = 0u32;
            unsafe { ResetEvent(event) };
            let mut ov = OVERLAPPED::default();
            ov.hEvent = event;
            let ok = unsafe {
                ReadFile(
                    self.pipe,
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    &mut got,
                    &mut ov,
                )
            };
            if ok == 0 {
                let err = last_error();
                if err == ERROR_IO_PENDING {
                    if unsafe { WaitForSingleObject(event, remaining_ms(deadline)) } == WAIT_TIMEOUT
                    {
                        unsafe { CancelIoEx(self.pipe, &ov) };
                        unsafe { WaitForSingleObject(event, 2000) };
                        break Err(anyhow::anyhow!(
                            "the holder did not answer within the deadline"
                        ));
                    }
                    if unsafe { GetOverlappedResult(self.pipe, &ov, &mut got, 1) } == 0 {
                        let err = last_error();
                        if err == ERROR_BROKEN_PIPE
                            || err == ERROR_NO_DATA
                            || err == ERROR_OPERATION_ABORTED
                        {
                            break Ok(None);
                        }
                        break Err(io::Error::from_raw_os_error(err as i32).into());
                    }
                } else if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                    break Ok(None);
                } else {
                    break Err(io::Error::from_raw_os_error(err as i32).into());
                }
            }
            if got == 0 {
                break Ok(None);
            }
            self.buf.extend_from_slice(&chunk[..got as usize]);
        };
        unsafe { CloseHandle(event) };
        outcome
    }
}

/// A dropped client closes its handle (the swap in
/// [`ChannelClient::disconnect`] keeps the close single): a client dropped
/// WITHOUT disconnecting would otherwise keep its connection open until the
/// process exits — on the pool that wedges its instance slot (the #277
/// hang's amplifier: a panicked test client leaked its handle and the
/// server's read never woke).
impl Drop for ChannelClient {
    fn drop(&mut self) {
        if self.pipe != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.pipe) };
        }
    }
}

/// Writes one request line within `deadline` (the deadline decides, p4's
/// one-deadline rule). A deadline exhaustion comes back as the
/// [`WriteDeadline`] marker — a LIVE-but-not-draining holder (p4's `silent`
/// signal); any other error is a genuine write failure (the holder is
/// gone). Fix-round-2 #2 — [`exchange`] maps the two differently (POSIX
/// parity: the POSIX twin maps `WouldBlock` → `TimedOut`).
///
/// Overlapped IO (fix for #277): see [`ChannelClient::read_line`] — the
/// blocking `WriteFile` never woke on the old slice time-out, so the
/// deadline was never re-checked. The write now runs overlapped and is
/// waited on with the real deadline; a time-out cancels the IO.
fn write_line(pipe: PipeHandle, bytes: &[u8], deadline: Instant) -> Result<()> {
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let outcome = write_line_overlapped(pipe, bytes, event, deadline);
    unsafe { CloseHandle(event) };
    outcome
}

fn write_line_overlapped(
    pipe: PipeHandle,
    bytes: &[u8],
    event: PipeHandle,
    deadline: Instant,
) -> Result<()> {
    let mut written = 0usize;
    while written < bytes.len() {
        if Instant::now() >= deadline {
            return Err(anyhow::Error::new(WriteDeadline));
        }
        let mut n = 0u32;
        unsafe { ResetEvent(event) };
        let mut ov = OVERLAPPED::default();
        ov.hEvent = event;
        let ok = unsafe {
            WriteFile(
                pipe,
                bytes[written..].as_ptr(),
                (bytes.len() - written).min(u32::MAX as usize) as u32,
                &mut n,
                &mut ov,
            )
        };
        if ok == 0 {
            let err = last_error();
            if err == ERROR_IO_PENDING {
                if unsafe { WaitForSingleObject(event, remaining_ms(deadline)) } == WAIT_TIMEOUT {
                    unsafe { CancelIoEx(pipe, &ov) };
                    unsafe { WaitForSingleObject(event, 2000) };
                    return Err(anyhow::Error::new(WriteDeadline));
                }
                if unsafe { GetOverlappedResult(pipe, &ov, &mut n, 1) } == 0 {
                    let err = last_error();
                    return Err(io::Error::from_raw_os_error(err as i32).into());
                }
            } else {
                return Err(io::Error::from_raw_os_error(err as i32).into());
            }
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "the pipe wrote no bytes").into());
        }
        written += n as usize;
    }
    Ok(())
}

/// The marker [`write_line`] leaves when its deadline runs out mid-write:
/// the holder is connected but not draining (p4's `silent` signal —
/// [`Exchange::TimedOut`]), unlike a genuine write failure (`ERROR_BROKEN_
/// PIPE` family — the holder is gone, [`Exchange::NobodyHeld`]).
/// Fix-round-2 #2 (the POSIX twin makes the same distinction).
#[derive(Debug)]
struct WriteDeadline;

impl std::fmt::Display for WriteDeadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the holder did not drain the request within the deadline")
    }
}

impl std::error::Error for WriteDeadline {}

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
/// (p4's `exchange`; the Windows mapping: no pipe / holder gone →
/// [`Exchange::NobodyHeld`], silent past the deadline →
/// [`Exchange::TimedOut`]).
///
/// Overlapped IO (fix for #277): the connect opens the pipe overlapped and
/// the answer read runs as an overlapped operation waited on with the real
/// deadline — the old blocking read never woke on the slice time-out, so a
/// silent holder hung this forever. See [`ChannelClient::read_line`].
pub fn exchange(path: &Path, req: &crate::server::Request, timeout: Duration) -> Result<Exchange> {
    let name = pipe_name_of(path);
    let wname = wide(&name);
    let deadline = Instant::now() + timeout;
    // Connect (a busy pipe is waited for within the deadline).
    let pipe = loop {
        let h = unsafe {
            CreateFileW(
                wname.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            break h;
        }
        let err = last_error();
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(Exchange::NobodyHeld);
        }
        if err == ERROR_PIPE_BUSY {
            if Instant::now() < deadline {
                if unsafe { WaitNamedPipeW(wname.as_ptr(), remaining_ms(deadline)) } == 0 {
                    // The wait itself failed or timed out — the deadline decides.
                    if Instant::now() >= deadline {
                        return Ok(Exchange::TimedOut);
                    }
                }
                continue;
            }
            return Ok(Exchange::TimedOut);
        }
        return Err(anyhow::anyhow!(
            "connecting to the pipe {name} (Win32 error {err})"
        ));
    };
    // Write the request.
    let write = write_line(pipe, format!("{}\n", req.to_line()).as_bytes(), deadline);
    if let Err(e) = write {
        unsafe { CloseHandle(pipe) };
        // Fix-round-2 #2: deadline exhaustion is a LIVE-but-not-draining
        // holder (p4's `silent` → TimedOut, POSIX parity); a genuine write
        // failure is a holder that went away mid-write (NobodyHeld). The
        // old shape collapsed both to NobodyHeld — a stuck server reported
        // as absent, the #9 label class.
        return Ok(if e.downcast_ref::<WriteDeadline>().is_some() {
            Exchange::TimedOut
        } else {
            Exchange::NobodyHeld
        });
    }
    // Read the answer (overlapped, waited on with the deadline).
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event.is_null() {
        unsafe { CloseHandle(pipe) };
        return Err(io::Error::last_os_error().into());
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let outcome = loop {
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = buf.drain(..=pos).collect();
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            match crate::server::framing::response_from_line(&String::from_utf8_lossy(&line))
                .with_context(|| format!("{name} answered no response line"))
            {
                Ok(response) => break Ok(Exchange::Answered(response)),
                Err(e) => break Err(e),
            }
        }
        if Instant::now() >= deadline {
            break Ok(Exchange::TimedOut);
        }
        let mut got = 0u32;
        unsafe { ResetEvent(event) };
        let mut ov = OVERLAPPED::default();
        ov.hEvent = event;
        let ok = unsafe {
            ReadFile(
                pipe,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut got,
                &mut ov,
            )
        };
        if ok == 0 {
            let err = last_error();
            if err == ERROR_IO_PENDING {
                if unsafe { WaitForSingleObject(event, remaining_ms(deadline)) } == WAIT_TIMEOUT {
                    unsafe { CancelIoEx(pipe, &ov) };
                    unsafe { WaitForSingleObject(event, 2000) };
                    break Ok(Exchange::TimedOut);
                }
                if unsafe { GetOverlappedResult(pipe, &ov, &mut got, 1) } == 0 {
                    let err = last_error();
                    if err == ERROR_BROKEN_PIPE
                        || err == ERROR_NO_DATA
                        || err == ERROR_OPERATION_ABORTED
                    {
                        break Ok(Exchange::NobodyHeld);
                    }
                    break Err(io::Error::from_raw_os_error(err as i32).into());
                }
            } else {
                break Ok(Exchange::NobodyHeld); // the holder went away
            }
        }
        if got == 0 {
            break Ok(Exchange::NobodyHeld);
        }
        buf.extend_from_slice(&chunk[..got as usize]);
    };
    unsafe { CloseHandle(event) };
    unsafe { CloseHandle(pipe) };
    outcome
}

fn remaining_ms(deadline: Instant) -> u32 {
    let ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    (ms.min(u32::MAX as u128) as u32).max(1)
}

/// The channel's pipe name (p4's `pipeOf`: `\\.\pipe\<app>-<32 hex of the
/// SHA-256 of the lowercased socket path>` — Windows paths name a file
/// whatever their letters' case, so the path is hashed in lower case; the
/// hash reuses the repo's existing `sha2` dep, no new one).
fn pipe_name_of(socket_path: &Path) -> String {
    use sha2::Digest;
    let lower = socket_path.to_string_lossy().to_lowercase();
    let digest = sha2::Sha256::digest(lower.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!(r"\\.\pipe\pi-rust-server-{}", &hex[..32])
}

/// A Rust string as a NUL-terminated wide string (the Win32 `LPCWSTR`).
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Cancels and closes one instance handle exactly once (the swap makes a
/// second run a no-op — fix-round-1 #3). Cancelling first keeps a blocked
/// IO off the closing handle.
fn close_instance(inst: &AtomicPtr<c_void>) {
    let h = inst.swap(INVALID_HANDLE_VALUE, Ordering::SeqCst);
    if h != INVALID_HANDLE_VALUE {
        unsafe { CancelIoEx(h, ptr::null()) };
        unsafe { CloseHandle(h) };
    }
}

fn last_error() -> u32 {
    unsafe { GetLastError() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Review round 1, BUG 4: a scope test whose client assert FAILS used
    /// to deadlock to the CI cancel — stop is happy-path-only, and a
    /// panicking assert leaves the serve thread joined-forever (the accept
    /// threads block in ConnectNamedPipe with no stop). The guard's Drop
    /// calls stop() during panic propagation; stop is idempotent, so the
    /// happy path's explicit stop is unchanged.
    struct StopGuard<'a>(&'a ServerChannel);

    impl Drop for StopGuard<'_> {
        fn drop(&mut self) {
            self.0.stop();
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-e7s1w-{}-{}",
            tag,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn ping_handler(req: crate::server::Request) -> Response {
        match req.command.as_str() {
            "ping" => Response::ok(req.id, "ping", Some(json!({"pong": req.params.get("n")}))),
            "boom" => Response::err(req.id, "boom", "the handler said no"),
            other => Response::err(req.id, other, format!("unknown command {other}")),
        }
    }

    #[test]
    fn pipe_name_is_the_p4_shape() {
        // \\.\pipe\pi-rust-server-<32 hex>, lowercased-path hash (p4 pipeOf).
        let name = pipe_name_of(Path::new(r"C:\Users\u\AppData\Local\pi-rust\SERVER.SOCK"));
        assert!(name.starts_with(r"\\.\pipe\pi-rust-server-"));
        let hash = &name[r"\\.\pipe\pi-rust-server-".len()..];
        assert_eq!(hash.len(), 32);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        // Case-insensitive: the same path in different cases hashes the same.
        assert_eq!(
            name,
            pipe_name_of(Path::new(r"c:\users\u\appdata\local\pi-rust\server.sock"))
        );
    }

    #[test]
    fn take_and_held() {
        let dir = temp_dir("take");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("a free name takes");
        };
        assert!(matches!(ServerChannel::take(&dir).unwrap(), Take::Held));
        channel.release();
        // The kernel freed the name with the handle — a fresh take wins again.
        assert!(matches!(ServerChannel::take(&dir).unwrap(), Take::Taken(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn serve_answers_requests_over_a_real_pipe() {
        let dir = temp_dir("serve");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        std::thread::scope(|s| {
            s.spawn(|| channel.serve(ping_handler).expect("serve"));
            let _guard = StopGuard(&channel);
            let mut client = ChannelClient::connect(&path).unwrap();
            let r = client
                .request(
                    &crate::server::Request::new("ping", json!({"n": 41})),
                    Duration::from_secs(5),
                )
                .unwrap();
            assert!(r.success);
            assert_eq!(r.data, Some(json!({"pong": 41})));
            let r2 = client
                .request(
                    &crate::server::Request::new("boom", json!({})),
                    Duration::from_secs(5),
                )
                .unwrap();
            assert!(!r2.success);
            client.disconnect();
            match exchange(
                &path,
                &crate::server::Request::new("nope", json!({})),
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
        // After stop the name is free again (the handle closed).
        match exchange(
            &path,
            &crate::server::Request::new("ping", json!({})),
            Duration::from_millis(300),
        )
        .unwrap()
        {
            Exchange::NobodyHeld | Exchange::TimedOut => {}
            other => panic!("the stopped server must not answer: {other:?}"),
        }
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_client_closing_mid_answer_does_not_kill_the_server() {
        // Fix-round-1 #1 (HIGH): a client that closes mid-answer
        // (fire-and-forget, or its deadline expired) made `WriteFile` fail
        // ERROR_BROKEN_PIPE, which propagated out of `serve` — the server
        // stopped serving EVERY subsequent client. The write path now ends
        // the connection normally; this test proves the server survives.
        let dir = temp_dir("client-gone");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        std::thread::scope(|s| {
            s.spawn(|| {
                channel
                    .serve(|req| {
                        if req.command == "slow" {
                            // The client is long gone by the time the
                            // answer is written — WriteFile hits the
                            // broken-pipe path.
                            std::thread::sleep(Duration::from_millis(300));
                        }
                        Response::ok(req.id, req.command.clone(), Some(json!({"pong": true})))
                    })
                    .expect("serve")
            });
            let _guard = StopGuard(&channel);
            // Client 1: ask `slow`, then close WITHOUT reading the answer.
            let client = ChannelClient::connect(&path).unwrap();
            let req = crate::server::Request::new("slow", json!({}));
            write_line(
                client.pipe,
                format!("{}\n", req.to_line()).as_bytes(),
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
            client.disconnect();
            // The server keeps serving: the NEXT client is answered.
            match exchange(
                &path,
                &crate::server::Request::new("ping", json!({})),
                Duration::from_secs(5),
            )
            .unwrap()
            {
                Exchange::Answered(r) => assert!(r.success, "the server survived: {r:?}"),
                other => panic!("the server must keep serving after a client vanishes: {other:?}"),
            }
            channel.stop();
        });
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn release_is_idempotent_and_never_double_closes() {
        // Fix-round-1 #3: `release()` then `Drop` (the documented pattern)
        // must not run a second `CloseHandle` on a handle value another
        // live handle may have reused in the meantime. The guarantee
        // itself rests on the swap-once code (release takes the handle
        // exactly once — a second run can only observe
        // INVALID_HANDLE_VALUE); this test exercises the hazard by
        // widening the reuse window (fix-round-2 #4: a burst of handles —
        // value reuse becomes near-certain; a fully deterministic variant
        // is not practically available on Windows).
        let dir = temp_dir("double-release");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        channel.release();
        // A BURST of live handles created AFTER the first release: under
        // the old (non-idempotent) release, the second CloseHandle could
        // close ANY handle whose value the OS handed back — the writes
        // below fail if one of them was closed.
        use std::io::Write;
        let mut live: Vec<std::fs::File> = (0..16)
            .map(|i| std::fs::File::create(dir.join(format!("live-{i}.txt"))).unwrap())
            .collect();
        channel.release(); // second release — a no-op by contract
        drop(channel); // Drop runs release() again — still a no-op
        for f in &mut live {
            f.write_all(b"still alive").unwrap();
        }
        drop(live);
        // The pipe's name is free again (the first release closed it).
        assert!(matches!(ServerChannel::take(&dir).unwrap(), Take::Taken(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_line_past_the_cap_closes_the_connection_and_the_server_survives() {
        // Fix-round-1 #5 (both platforms): a peer streaming bytes without
        // `\n` past MAX_LINE_BYTES gets its connection closed — unbounded
        // accumulation could OOM the server. The Windows overflow check is
        // strict (`buf + chunk > cap`), so the payload must run PAST the
        // cap; the typed error answer is then best effort (the disconnect
        // can overtake it on the client side), and what the design
        // guarantees — connection closed, server survives — is what this
        // test asserts. (The POSIX twin uses an exactly-at-cap payload,
        // whose clean close makes the answer deterministic there.)
        let dir = temp_dir("line-cap");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        std::thread::scope(|s| {
            s.spawn(|| channel.serve(ping_handler).expect("serve"));
            let _guard = StopGuard(&channel);
            let mut client = ChannelClient::connect(&path).unwrap();
            let payload = vec![b'x'; MAX_LINE_BYTES + 4096];
            // The server closes the connection once the cap is passed —
            // the write may fail with the broken pipe (fine: the cap was
            // hit).
            let _ = write_line(
                client.pipe,
                &payload,
                Instant::now() + Duration::from_secs(10),
            );
            // The connection ends; the typed error answer arrives when it
            // beats the disconnect (best effort — checked when present).
            if let Ok(Some(line)) = client.read_line(Instant::now() + Duration::from_secs(5)) {
                assert!(line.contains("cap"), "the overflow is answered: {line}");
            }
            // The server survived: a fresh client is served.
            match exchange(
                &path,
                &crate::server::Request::new("ping", json!({})),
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
    fn exchange_with_a_silent_holder_times_out() {
        // Fix-round-1 #6 (the POSIX mirror): a holder that reads the
        // request but never answers must produce Exchange::TimedOut — the
        // one-deadline rule. This is ALSO the first runtime check that the
        // client's slice time-out fires on an empty-buffer read (the
        // assumption finding 6 flagged); CI (windows-latest) is the first
        // pass.
        let dir = temp_dir("silent");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        std::thread::scope(|s| {
            s.spawn(|| {
                channel
                    .serve(|req| {
                        if req.command == "hold" {
                            // Silent past the caller's deadline.
                            std::thread::sleep(Duration::from_secs(1));
                        }
                        Response::ok(req.id, req.command.clone(), Some(json!({})))
                    })
                    .expect("serve")
            });
            let _guard = StopGuard(&channel);
            let rep = exchange(
                &path,
                &crate::server::Request::new("hold", json!({})),
                Duration::from_millis(300),
            )
            .unwrap();
            assert!(
                matches!(rep, Exchange::TimedOut),
                "the silent holder times out: {rep:?}"
            );
            channel.stop();
        });
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_panicking_handler_answers_an_error_and_the_server_survives() {
        // Fix-round-1 #7: the pipe serves synchronously — a panicking
        // command used to unwind out of the serve loop (the POSIX side
        // isolates per connection thread). The handler call is caught:
        // the request gets a typed error answer, the server lives.
        let dir = temp_dir("panic");
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        std::thread::scope(|s| {
            s.spawn(|| {
                channel
                    .serve(|req| {
                        if req.command == "panic" {
                            panic!("the handler exploded");
                        }
                        Response::ok(req.id, req.command.clone(), Some(json!({})))
                    })
                    .expect("serve")
            });
            let _guard = StopGuard(&channel);
            let mut client = ChannelClient::connect(&path).unwrap();
            let r = client
                .request(
                    &crate::server::Request::new("panic", json!({})),
                    Duration::from_secs(5),
                )
                .unwrap();
            assert!(!r.success);
            assert!(r.error.unwrap().contains("panic"));
            // The server (and the connection) survive the panic.
            let r2 = client
                .request(
                    &crate::server::Request::new("ping", json!({})),
                    Duration::from_secs(5),
                )
                .unwrap();
            assert!(r2.success);
            client.disconnect();
            channel.stop();
        });
        channel.release();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exchange_without_a_holder_is_nobody() {
        let dir = temp_dir("nobody");
        let path = socket_path(&dir);
        match exchange(
            &path,
            &crate::server::Request::new("ping", json!({})),
            Duration::from_millis(200),
        )
        .unwrap()
        {
            Exchange::NobodyHeld => {}
            other => panic!("expected NobodyHeld, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Review round 2 (the discrimination gap): every assertion below ALSO
    /// passed on the PRE-fix code — pre-fix release closed the handles
    /// under the live accept threads, and close_instance's CancelIoEx woke
    /// them with ERROR_OPERATION_ABORTED while stop was UNSET → each of the
    /// 8 instances took the fatal-log branch ("an instance's accept loop
    /// ended with an error") and exited cleanly. The corelog capture (the
    /// coreext/bridge sink-swap pattern — SINK_LOCK serializes it) asserts
    /// ZERO such lines: pre-fix guarantees ~8, post-fix none (the threads
    /// exit via the ABORTED-with-stop-set clean break).
    #[tokio::test]
    async fn release_while_serving_joins_the_threads_before_closing() {
        // Review round 1, BUG 1 (HIGH): release()/Drop closed handles live
        // accept threads may still use — the handle value the OS hands to
        // another object (the idempotency test's 16-file churn proves the
        // reuse is near-certain), so an in-flight WriteFile could write
        // into an unrelated file/pipe. The fix: release() stops, joins any
        // handles it finds, and only then closes. This test runs release()
        // WHILE serve is active: the server answered until the release's
        // stop landed, the release completed cleanly (no panic, no
        // corruption — its drain always finds the vec empty here: the
        // `serving` gate clears only at serve's return, AFTER serve's own
        // take+join, so release never touches a live serve's handles), and
        // serve() — its own take+join still finding its handles — returned;
        // after serve returned the name is free (a fresh take succeeds).
        let _guard = crate::corelog::SINK_LOCK.lock().await;
        let dir = temp_dir("release-joins");
        let log_path = dir.join("corelog.txt");
        crate::corelog::set_log_file(&log_path);
        let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
            panic!("take");
        };
        let path = channel.path().to_path_buf();
        std::thread::scope(|s| {
            s.spawn(|| channel.serve(ping_handler).expect("serve"));
            let _guard = StopGuard(&channel);
            // The server answers while serve is active.
            match exchange(
                &path,
                &crate::server::Request::new("ping", json!({})),
                Duration::from_secs(5),
            )
            .unwrap()
            {
                Exchange::Answered(r) => assert!(r.success, "the server answers: {r:?}"),
                other => panic!("expected an answer, got {other:?}"),
            }
            // release() WHILE serve is active: stop → wait out the serving
            // gate → drain → close. Pre-fix this closed under live threads.
            // It completes here without panicking; the serve thread returns
            // right after (its own take+join finds its handles still in the
            // registry — the serving gate PREVENTS release from draining a
            // live serve's handles: `serving` clears only at serve's return,
            // AFTER serve's own join, so release's drain always finds the
            // vec empty) and the scope ends.
            channel.release();
        });
        // After serve returned, the name is free: a fresh take succeeds.
        assert!(matches!(ServerChannel::take(&dir).unwrap(), Take::Taken(_)));
        // Double release + Drop after the fact — idempotent no-ops.
        channel.release();
        drop(channel);
        // The capture: ZERO fatal accept-loop lines across the whole test
        // (the pre-fix shape logs one per instance here).
        let got = std::fs::read_to_string(&log_path).unwrap_or_default();
        let fatal = got
            .lines()
            .filter(|l| l.contains("accept loop ended with an error"))
            .count();
        assert_eq!(
            fatal, 0,
            "release-joins must not log the ABORTED-with-stop-unset fatal (the pre-fix shape logs one per instance): {got:?}"
        );
        crate::corelog::reset();
        drop(_guard);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
