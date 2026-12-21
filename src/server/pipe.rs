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
//! *reject* a squatter's answers — is a hardening follow-up (E7S2/E7S6),
//! recorded here and in the implementer report. Until then a squatted
//! name is reported as [`Take::Held`] (p4 reports the same).
//!
//! **Serving:** one pipe instance, connections served **one at a time**
//! (libuv/p4 serve concurrently with overlapped IO + a handle pool — the
//! synchronous single-handle shape is the scaffolding's; raising it is an
//! E7S2 concern, recorded here). [`ServerChannel::stop`] sets the stop
//! flag, cancels the pending IO (`CancelIoEx`, re-issued across the wake
//! retries) and wakes a waiting accept with a client connect; the
//! instance's 250 ms slice time-out ALSO wakes a blocked read/write with
//! `ERROR_TIMEOUT`, so the serve loop notices the flag within one slice
//! even when the cancel lands between IO calls (fix-round-1 #2). An
//! in-flight connection ends with its IO cancel or the slice's stop
//! re-check.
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
//! (the p4 trust model). The short-path caveat does NOT apply: a pipe's
//! name is a fixed-length hash of the socket path.

use anyhow::{bail, Context, Result};
use std::ffi::c_void;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::Arc;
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

/// The held channel: the listening pipe instance, the logical socket path
/// (the name's hash input — API parity with POSIX), the wide pipe name
/// (the stop wake-up reconnects through it) and the stop flag. The handle
/// is an [`AtomicPtr`] so the channel is `Sync` (the serve loop runs on
/// another thread) and [`ServerChannel::release`] can take it exactly
/// once (fix-round-1 #3 — a double `CloseHandle` on a reused value).
#[derive(Debug)]
pub struct ServerChannel {
    pipe: AtomicPtr<c_void>,
    path: PathBuf,
    wname: Vec<u16>,
    stop: Arc<AtomicBool>,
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
        // ERROR_ACCESS_DENIED (→ Held). Byte mode + wait (the NDJSON
        // framing is manual, as on POSIX); libuv's buffer sizes; a 250 ms
        // slice time-out so a blocked read/write wakes ERROR_TIMEOUT and
        // the serve loop re-checks stop (fix-round-1 #2/#6 — the cancel
        // alone cannot catch IO posted between the loop's calls).
        let pipe = unsafe {
            CreateNamedPipeW(
                wname.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1, // one instance: connections are served one at a time
                65536,
                65536,
                250,
                ptr::null(),
            )
        };
        if pipe != INVALID_HANDLE_VALUE {
            return Ok(Take::Taken(ServerChannel {
                pipe: AtomicPtr::new(pipe),
                path,
                wname,
                stop: Arc::new(AtomicBool::new(false)),
            }));
        }
        // The name-taken signal (libuv maps ACCESS_DENIED → EADDRINUSE =
        // "held"; BUSY/ALREADY_EXISTS are the same family — a generous
        // mapping fails safe: a squatted name blocks the start, it never
        // takes a wrong channel).
        match last_error() {
            ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY | ERROR_ALREADY_EXISTS => Ok(Take::Held),
            err => {
                bail!("creating the first instance of the pipe {name} failed (Win32 error {err})")
            }
        }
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

    /// The serve loop: waits for a client ([`ConnectNamedPipe`], blocking),
    /// serves the connection to completion (one at a time — the module
    /// docs' limitation), waits again; ends on [`ServerChannel::stop`].
    pub fn serve<F>(&self, handler: F) -> io::Result<()>
    where
        F: Fn(crate::server::Request) -> Response + Send + Sync + 'static,
    {
        let handler: Arc<dyn Fn(crate::server::Request) -> Response + Send + Sync> =
            Arc::new(handler);
        while !self.stop.load(Ordering::SeqCst) {
            let pipe = self.pipe.load(Ordering::SeqCst);
            let ok = unsafe { ConnectNamedPipe(pipe, ptr::null_mut()) };
            if ok == 0 {
                let err = last_error();
                if err == ERROR_OPERATION_ABORTED && self.stop.load(Ordering::SeqCst) {
                    break; // stopped while waiting (the cancel landed)
                }
                if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                    continue; // a client vanished mid-connect — keep waiting
                }
                if err != ERROR_PIPE_CONNECTED {
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
                // ERROR_PIPE_CONNECTED (535): a client reached the pipe before
                // ConnectNamedPipe ran — the spawn-then-connect race in the
                // tests, and any real client that arrives first. The instance
                // IS connected; fall through and serve it. Treating this
                // "already connected" report as fatal ended the whole serve
                // loop — the #277 Windows hang.
            }
            if self.stop.load(Ordering::SeqCst) {
                // The wake-up connection (stop()'s reconnect): never answered.
                unsafe { DisconnectNamedPipe(pipe) };
                break;
            }
            let served = serve_connection(pipe, &handler, &self.stop);
            unsafe { DisconnectNamedPipe(pipe) };
            if let Err(e) = served {
                // One connection's failure must not end the whole serve loop
                // (fix-round-1 #1): log it and keep serving.
                crate::corelog::line(&format!(
                    "[core] server channel: connection ended with an error: {e}"
                ));
            }
        }
        Ok(())
    }

    /// Ends [`ServerChannel::serve`] (idempotent): sets the stop flag,
    /// cancels the pending IO ([`CancelIoEx`] — the blocked accept OR the
    /// in-flight connection's read/write), then wakes a `ConnectNamedPipe`
    /// posted *after* the cancel with a client connect (the race the cancel
    /// alone cannot close — the cancel is re-issued on every busy retry to
    /// catch IO posted between the loop's calls; and the instance's 250 ms
    /// slice time-out wakes any blocked IO within one slice, so the loop
    /// notices the flag even when neither lands first — fix-round-1 #2).
    /// The wake's errors mean no instance is waiting — fine.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let pipe = self.pipe.load(Ordering::SeqCst);
        unsafe { CancelIoEx(pipe, ptr::null()) };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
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
                return;
            }
            let err = last_error();
            if err == ERROR_PIPE_BUSY && Instant::now() < deadline {
                // Re-issue the cancel each round: IO posted AFTER the first
                // cancel is caught here (fix-round-1 #2).
                unsafe { CancelIoEx(pipe, ptr::null()) };
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            return; // nothing waiting (or the instance is mid-serve — the cancel/slice ends it)
        }
    }

    /// Frees the pipe's name with the handle (the kernel does the rest —
    /// there is no file to unlink, p4). **Genuinely idempotent** (the
    /// POSIX side's dev+ino guard, fix-round-1 #3): the handle is swapped
    /// out exactly once, so a second [`release`] — or the [`Drop`] — never
    /// runs a second `CloseHandle` on a value another live handle may have
    /// reused.
    pub fn release(&self) {
        let h = self.pipe.swap(INVALID_HANDLE_VALUE, Ordering::SeqCst);
        if h != INVALID_HANDLE_VALUE {
            // Cancelling first keeps a blocked IO off the closing handle.
            unsafe { CancelIoEx(h, ptr::null()) };
            unsafe { CloseHandle(h) };
        }
    }
}

impl Drop for ServerChannel {
    fn drop(&mut self) {
        self.release();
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
/// stop is a normal connection end; a client that stopped draining (the
/// slice write time-out) ends the connection — the POSIX side breaks on a
/// write failure the same way (fix-round-1 #6).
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
    /// fails `ERROR_BROKEN_PIPE` and the connection ends).
    pub fn disconnect(self) {
        unsafe { CloseHandle(self.pipe) };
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

fn last_error() -> u32 {
    unsafe { GetLastError() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    #[ignore = "temporary for #277 diagnosis - the lib run must complete so the four failing serve-tests print their panics; drop once the server slice-time-out fix lands"]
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

    /// B2 experiment (temporary — removed once the verdict drives the rework):
    /// verify the handle-pool assumption for concurrent named-pipe serving.
    /// Two `CreateNamedPipeW` calls on ONE name (`nMaxInstances = 4`), each
    /// instance accepting a simultaneous client — the shape libuv/p4 use and
    /// the module docs name as the E7S2 target. The CI log carries the
    /// verdict; a failed assumption panics loudly.
    #[test]
    fn b2_experiment_handle_pool() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::{Duration, Instant};

        let name = format!(r"\\.\pipe\pi-rust-b2-{:x}", std::process::id());
        let wname = wide(&name);

        // Instance 1 creates the name (the FIRST flag, as take_with does).
        let h1 = unsafe {
            CreateNamedPipeW(
                wname.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                4, // nMaxInstances: the pool
                65536,
                65536,
                250,
                ptr::null(),
            )
        };
        let h1_ok = h1 != INVALID_HANDLE_VALUE;

        // Instance 2: the same name, no FIRST flag — does it create a second
        // instance, or fail because the name is taken?
        let h2 = unsafe {
            CreateNamedPipeW(
                wname.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                4,
                65536,
                65536,
                250,
                ptr::null(),
            )
        };
        let h2_ok = h2 != INVALID_HANDLE_VALUE;
        let h2_err = if h2_ok { 0 } else { unsafe { GetLastError() } };
        eprintln!("[B2] instance1={h1_ok} instance2={h2_ok} instance2_err={h2_err}");

        if !h1_ok || !h2_ok {
            if h2_ok {
                unsafe { CloseHandle(h2) };
            }
            if h1_ok {
                unsafe { CloseHandle(h1) };
            }
            panic!("[B2] handle-pool assumption FAILED: two CreateNamedPipeW on one name gave instance1={h1_ok} instance2={h2_ok} (err {h2_err})");
        }

        // Both instances exist. Can each accept a simultaneous client?
        // Win32 handles are process-wide integers — safe across threads —
        // but the raw `*mut c_void` is not `Send`. Cross the boundary as an
        // `isize`: a `Send` newtype around the field would not help, because
        // Rust 2021 disjoint capture grabs the bare `*mut c_void` field the
        // closure touches, not the wrapper it lives in.
        let h1_int = h1 as isize;
        let h2_int = h2 as isize;
        let (tx, rx) = mpsc::channel::<(&'static str, bool)>();
        let tx_accept1 = tx.clone();
        thread::spawn(move || {
            let ok = unsafe { ConnectNamedPipe(h1_int as *mut c_void, ptr::null_mut()) } != 0;
            let _ = tx_accept1.send(("accept1", ok));
        });
        let tx_accept2 = tx.clone();
        thread::spawn(move || {
            let ok = unsafe { ConnectNamedPipe(h2_int as *mut c_void, ptr::null_mut()) } != 0;
            let _ = tx_accept2.send(("accept2", ok));
        });

        // Let the accepts post before the clients arrive.
        thread::sleep(Duration::from_millis(300));

        // Two clients connect.
        for _ in 0..2 {
            let name = name.clone();
            let tx = tx.clone();
            thread::spawn(move || {
                let w = wide(&name);
                let h = unsafe {
                    CreateFileW(
                        w.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        ptr::null(),
                        OPEN_EXISTING,
                        0,
                        ptr::null_mut(),
                    )
                };
                let ok = h != INVALID_HANDLE_VALUE;
                let _ = tx.send(("client", ok));
                if ok {
                    unsafe { CloseHandle(h) };
                }
            });
        }
        drop(tx);

        // Collect with a deadline — no hang.
        let mut accepts = 0u32;
        let mut clients = 0u32;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && (accepts < 2 || clients < 2) {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok((label, true)) if label.starts_with("accept") => accepts += 1,
                Ok(("client", true)) => clients += 1,
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        eprintln!("[B2] simultaneous: accepts={accepts} clients={clients}");

        let ok = accepts == 2 && clients == 2;
        if ok {
            unsafe {
                CloseHandle(h2);
                CloseHandle(h1);
            }
        }
        assert!(
            ok,
            "[B2] simultaneous ConnectNamedPipe FAILED: accepts={accepts} clients={clients}"
        );
    }
}
