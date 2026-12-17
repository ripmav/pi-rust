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
//! E7S2 concern, recorded here). [`ServerChannel::stop`] cancels the
//! pending IO (`CancelIoEx`) and wakes a waiting accept with a client
//! connect; an in-flight connection ends with its IO cancel.
//!
//! **Trust:** the data dir is private to the user's profile; the pipe's
//! default ACL lets the owner's processes connect — no token travels
//! (the p4 trust model). The short-path caveat does NOT apply: a pipe's
//! name is a fixed-length hash of the socket path.

use anyhow::{bail, Context, Result};
use std::io;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BROKEN_PIPE,
    ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY,
    ERROR_SEM_TIMEOUT, ERROR_TIMEOUT, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, SetNamedPipeHandleState,
    WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::IO::CancelIoEx;

use crate::server::framing::{request_from_line, Response};
use crate::server::{ensure_data_dir, socket_path};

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
/// (the stop wake-up reconnects through it) and the stop flag.
#[derive(Debug)]
pub struct ServerChannel {
    pipe: PipeHandle,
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
        // framing is manual, as on POSIX); libuv's buffer sizes.
        let pipe = unsafe {
            CreateNamedPipeW(
                wname.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1, // one instance: connections are served one at a time
                65536,
                65536,
                0, // no default time-out: the holder blocks (stop cancels)
                ptr::null(),
            )
        };
        if pipe != INVALID_HANDLE_VALUE {
            return Ok(Take::Taken(ServerChannel {
                pipe,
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
            let ok = unsafe { ConnectNamedPipe(self.pipe, ptr::null_mut()) };
            if ok == 0 {
                let err = last_error();
                if err == ERROR_OPERATION_ABORTED && self.stop.load(Ordering::SeqCst) {
                    break; // stopped while waiting (the cancel landed)
                }
                if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                    continue; // a client vanished mid-connect — keep waiting
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            if self.stop.load(Ordering::SeqCst) {
                // The wake-up connection (stop()'s reconnect): never answered.
                unsafe { DisconnectNamedPipe(self.pipe) };
                break;
            }
            let served = serve_connection(self.pipe, &handler);
            unsafe { DisconnectNamedPipe(self.pipe) };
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
    /// alone cannot close). The wake's errors mean no instance is waiting —
    /// fine.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        unsafe { CancelIoEx(self.pipe, ptr::null()) };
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
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            return; // nothing waiting (or the instance is mid-serve — the cancel ends it)
        }
    }

    /// Frees the pipe's name with the handle (the kernel does the rest —
    /// there is no file to unlink, p4). Idempotent; [`Drop`] runs it too.
    pub fn release(&self) {
        // Cancelling first keeps a blocked IO off the closing handle.
        unsafe { CancelIoEx(self.pipe, ptr::null()) };
        unsafe { CloseHandle(self.pipe) };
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
/// either side, read or write) or its IO is cancelled
/// ([`ServerChannel::stop`]).
fn serve_connection(
    pipe: PipeHandle,
    handler: &Arc<dyn Fn(crate::server::Request) -> Response + Send + Sync>,
) -> io::Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        // Answer every complete line buffered so far.
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line).into_owned();
            let line = line.trim_end_matches(['\r', '\n']).to_string();
            if line.is_empty() {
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
            if let Err(e) = write_all(pipe, format!("{}\n", response.to_line()).as_bytes()) {
                // A client that closed mid-answer is a NORMAL connection end
                // on the write path too (fix-round-1 #1 — it used to kill
                // the whole serve loop): mirror the read path's errors.
                if is_client_gone(&e) {
                    return Ok(());
                }
                return Err(e);
            }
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
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        if got == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..got as usize]);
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
                    0,
                    ptr::null_mut(),
                )
            };
            if pipe != INVALID_HANDLE_VALUE {
                // Slice time-outs (250 ms): the deadline loops below check
                // the real deadline; a slice time-out just re-enters them.
                let slice = 250u32;
                unsafe { SetNamedPipeHandleState(pipe, ptr::null(), ptr::null(), &slice) };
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
        write_line(self.pipe, req.to_line().as_bytes(), deadline)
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
    fn read_line(&mut self, deadline: Instant) -> Result<Option<String>> {
        let mut chunk = [0u8; 4096];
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
            if Instant::now() >= deadline {
                bail!("the holder did not answer within the deadline");
            }
            let mut got = 0u32;
            let ok = unsafe {
                ReadFile(
                    self.pipe,
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    &mut got,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = last_error();
                if err == ERROR_TIMEOUT || err == ERROR_SEM_TIMEOUT {
                    continue; // the slice ran out — the deadline decides
                }
                if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                    return Ok(None); // the holder closed
                }
                return Err(io::Error::from_raw_os_error(err as i32).into());
            }
            if got == 0 {
                return Ok(None);
            }
            self.buf.extend_from_slice(&chunk[..got as usize]);
        }
    }
}

/// Writes one request line within `deadline` (a full pipe buffer slices —
/// the deadline decides, p4's one-deadline rule).
fn write_line(pipe: PipeHandle, bytes: &[u8], deadline: Instant) -> Result<()> {
    let mut written = 0usize;
    while written < bytes.len() {
        if Instant::now() >= deadline {
            bail!("the holder did not drain the request within the deadline");
        }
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
            let err = last_error();
            if err == ERROR_TIMEOUT || err == ERROR_SEM_TIMEOUT {
                continue;
            }
            return Err(io::Error::from_raw_os_error(err as i32).into());
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "the pipe wrote no bytes").into());
        }
        written += n as usize;
    }
    Ok(())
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
/// (p4's `exchange`; the Windows mapping: no pipe / holder gone →
/// [`Exchange::NobodyHeld`], silent past the deadline →
/// [`Exchange::TimedOut`]).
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
                0,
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
    let slice = 250u32;
    unsafe { SetNamedPipeHandleState(pipe, ptr::null(), ptr::null(), &slice) };
    // Write the request.
    let write = write_line(pipe, req.to_line().as_bytes(), deadline);
    if write.is_err() {
        unsafe { CloseHandle(pipe) };
        return Ok(Exchange::NobodyHeld); // the holder went away mid-write
    }
    // Read the answer.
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
            let response =
                crate::server::framing::response_from_line(&String::from_utf8_lossy(&line))
                    .with_context(|| format!("{name} answered no response line"))?;
            unsafe { CloseHandle(pipe) };
            return Ok(Exchange::Answered(response));
        }
        if Instant::now() >= deadline {
            unsafe { CloseHandle(pipe) };
            return Ok(Exchange::TimedOut);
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
            if err == ERROR_TIMEOUT || err == ERROR_SEM_TIMEOUT {
                continue;
            }
            unsafe { CloseHandle(pipe) };
            return Ok(Exchange::NobodyHeld); // the holder went away
        }
        if got == 0 {
            unsafe { CloseHandle(pipe) };
            return Ok(Exchange::NobodyHeld);
        }
        buf.extend_from_slice(&chunk[..got as usize]);
    }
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
            let mut client = ChannelClient::connect(&path).unwrap();
            let req = crate::server::Request::new("slow", json!({}));
            write_line(
                client.pipe,
                req.to_line().as_bytes(),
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
}
