//! E7S1 — the private socket channel e2e: connect/ask/answer over a real
//! socket (the story's acceptance — a PLAIN integration test: no PTY, no
//! sidecar, no binary spawn).
//!
//! The channel is the p4 server architecture's foundation (ADR 0008, Epic
//! E7): a unix domain socket at `<data-dir>/server.sock` on POSIX, a named
//! pipe on Windows, in a private 0700 data dir; trust = the OS user, no
//! token; the socket doubles as the single-instance lock.
//!
//! The core flows run on every platform (the same public API —
//! `pi_rust::server`); the POSIX-only lock mechanics (stale cleanup) are
//! gated `#[cfg(unix)]` — Windows pipes carry no stale state (the kernel
//! frees the pipe's name at process exit, the p4 comment). The lock's
//! probe/wait mechanics and the exchange shapes have their in-crate homes
//! (`src/server/channel.rs` / `src/server/pipe.rs` `mod tests` — the
//! matrix at `docs/tests/e7s1-socket-channel.md` maps them).

#[cfg(unix)]
use pi_rust::server::LockPolicy;
use pi_rust::server::{
    ensure_data_dir, exchange, socket_path, ChannelClient, Exchange, Request, Response,
    ServerChannel, Take,
};
use serde_json::json;
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::time::Duration;

/// A SHORT temp dir on purpose (fix-round-3 — the macOS CI): the take binds
/// a temporary `.pi-tmp-<8hex>-server.sock` (29 bytes with the separator)
/// and the macOS budget is 103 bytes (`MAX_SOCKET_PATH_BYTES`) with the CI
/// runner's TMPDIR at 49 — the data dir must be ≤ 25 bytes (≲24 with
/// margin); `pi-e7s1-e2e-<tag>-<6hex>` is ≤ 24 for every binding tag below
/// (temp ≤ 102; `nobody` — 25 — never binds). The deep-TMPDIR caveat is
/// `src/server/mod.rs`'s; the E7S6 short link covers deep data dirs
/// (tests/e7s6_file_layout.rs) — this suite keeps the short shape; the
/// typed guard stays.
fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pi-e7s1-e2e-{}-{}",
        tag,
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The test handler: `ping` echoes `params.n`, `boom` fails with a fixed
/// message, anything else is a typed unknown-command error.
fn ping_handler(req: Request) -> Response {
    match req.command.as_str() {
        "ping" => Response::ok(req.id, "ping", Some(json!({"pong": req.params.get("n")}))),
        "boom" => Response::err(req.id, "boom", "the handler said no"),
        other => Response::err(req.id, other, format!("unknown command {other}")),
    }
}

/// Review round 1, BUG 4: a scope test whose client assert FAILS used to
/// deadlock to the CI cancel — the serve thread is joined-forever (stop is
/// happy-path-only; the accept threads block in ConnectNamedPipe with no
/// stop). The guard's Drop calls stop() during panic propagation; stop is
/// idempotent, so the happy path's explicit stop is unchanged.
struct StopGuard<'a>(&'a ServerChannel);

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// The acceptance e2e: connect/ask/answer over a real socket — a server on
/// the channel, a client asking and answering over the wire, the private
/// dir, and the release leaving nothing behind.
#[test]
fn e2e_connect_ask_answer_over_a_real_socket() {
    let dir = temp_dir("e2e");
    // A fresh dir (not pre-created): the take creates it — THAT is the dir
    // that gets 0700.
    std::fs::remove_dir_all(&dir).ok();
    let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
        panic!("a free data dir takes the channel");
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "the data dir is private (0700)");
        assert!(
            std::fs::symlink_metadata(channel.path())
                .unwrap()
                .file_type()
                .is_socket(),
            "the channel is a unix domain socket at <data-dir>/server.sock"
        );
        assert_eq!(channel.path(), socket_path(&dir));
    }
    let path = channel.path().to_path_buf();
    std::thread::scope(|s| {
        s.spawn(|| channel.serve(ping_handler).expect("serve"));
        let _guard = StopGuard(&channel);
        // Ask + answer, several requests on one connection.
        let mut client = ChannelClient::connect(&path).unwrap();
        let r = client
            .request(
                &Request::new("ping", json!({"n": 41})),
                Duration::from_secs(10),
            )
            .unwrap();
        assert!(r.success, "the ping answers: {r:?}");
        assert_eq!(r.command, "ping");
        assert_eq!(r.data, Some(json!({"pong": 41})));
        let r2 = client
            .request(&Request::new("boom", json!({})), Duration::from_secs(10))
            .unwrap();
        assert!(!r2.success);
        assert_eq!(r2.error.as_deref(), Some("the handler said no"));
        // The typed unknown-command error (the handler's shape).
        match exchange(
            &path,
            &Request::new("nope", json!({})),
            Duration::from_secs(10),
        )
        .unwrap()
        {
            Exchange::Answered(r) => {
                assert!(!r.success);
                assert!(r.error.unwrap().contains("unknown command"));
            }
            other => panic!("expected an answer, got {other:?}"),
        }
        client.disconnect();
        channel.stop();
    });
    // The release leaves nothing behind (POSIX: the socket file; Windows:
    // the kernel frees the pipe's name with the handle).
    channel.release();
    #[cfg(unix)]
    assert!(!path.exists(), "the release removed the socket file");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The lock: a second server must detect the running instance.
#[test]
fn e2e_second_instance_detects_the_running_server() {
    let dir = temp_dir("held");
    let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
        panic!("first take");
    };
    assert!(
        matches!(ServerChannel::take(&dir).unwrap(), Take::Held),
        "a second take sees the running server"
    );
    // And the channel still answers while held.
    let path = channel.path().to_path_buf();
    std::thread::scope(|s| {
        s.spawn(|| channel.serve(ping_handler).expect("serve"));
        let _guard = StopGuard(&channel);
        match exchange(
            &path,
            &Request::new("ping", json!({})),
            Duration::from_secs(10),
        )
        .unwrap()
        {
            Exchange::Answered(r) => assert!(r.success),
            other => panic!("the running server answers: {other:?}"),
        }
        channel.stop();
    });
    channel.release();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The lock's stale side (POSIX): a killed holder's socket file is cleaned
/// up and the take proceeds. (`stale_after: 0` — the test does not wait
/// out the default threshold; the wait mechanics are unit-tested in
/// `src/server/channel.rs`.) Windows: no stale state exists (the kernel
/// frees the pipe's name) — the unit suite there covers take-after-release.
#[cfg(unix)]
#[test]
fn e2e_stale_lock_is_cleaned_up() {
    let dir = temp_dir("stale");
    let path = socket_path(&dir);
    // A killed holder's file: bound, listener dropped — the file stays,
    // nobody listens (std does not unlink on drop).
    let dead = std::os::unix::net::UnixListener::bind(&path).unwrap();
    drop(dead);
    let policy = LockPolicy {
        stale_after: Duration::ZERO,
        ..LockPolicy::default()
    };
    let Take::Taken(channel) = ServerChannel::take_with(&dir, &policy).unwrap() else {
        panic!("the dead lock file is cleaned up and the take proceeds");
    };
    // The new channel is live and answers.
    let p = channel.path().to_path_buf();
    std::thread::scope(|s| {
        s.spawn(|| channel.serve(ping_handler).expect("serve"));
        let _guard = StopGuard(&channel);
        match exchange(
            &p,
            &Request::new("ping", json!({})),
            Duration::from_secs(10),
        )
        .unwrap()
        {
            Exchange::Answered(r) => assert!(r.success),
            other => panic!("the new server answers: {other:?}"),
        }
        channel.stop();
    });
    channel.release();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The one-shot exchange shape: no holder on the channel → NobodyHeld
/// (p4's `none`).
#[test]
fn e2e_exchange_without_a_holder_is_nobody() {
    let dir = temp_dir("nobody");
    ensure_data_dir(&dir).unwrap();
    match exchange(
        &socket_path(&dir),
        &Request::new("ping", json!({})),
        Duration::from_millis(500),
    )
    .unwrap()
    {
        Exchange::NobodyHeld => {}
        other => panic!("expected NobodyHeld, got {other:?}"),
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The wire: nested + unicode params survive the real socket (the NDJSON
/// framing's escape rules end to end).
#[test]
fn e2e_framing_round_trips_nested_and_unicode_params() {
    let dir = temp_dir("frame");
    let Take::Taken(channel) = ServerChannel::take(&dir).unwrap() else {
        panic!("take");
    };
    let path = channel.path().to_path_buf();
    std::thread::scope(|s| {
        s.spawn(|| {
            channel
                .serve(|req| {
                    // Echo the params back — the wire round-trip IS the answer.
                    Response::ok(req.id, req.command.clone(), Some(req.params))
                })
                .expect("serve")
        });
        let _guard = StopGuard(&channel);
        let params = json!({"text": "grüße\nzwei zeilen", "nested": {"a": [1, 2, {"b": null}]}});
        let mut client = ChannelClient::connect(&path).unwrap();
        let r = client
            .request(
                &Request::new("echo", params.clone()),
                Duration::from_secs(10),
            )
            .unwrap();
        assert!(r.success);
        assert_eq!(r.data, Some(params));
        client.disconnect();
        channel.stop();
    });
    channel.release();
    std::fs::remove_dir_all(&dir).unwrap();
}

// The framing unit vectors (envelope shapes, `\r` stripping, malformed
// lines), the lock mechanics (probe, stale wait-out, non-socket refusal,
// the own-inode release guard, the exchange shapes, malformed-line
// handling) and the data-dir resolution are unit-tested in
// `src/server/channel.rs` / `src/server/framing.rs` / `src/server/mod.rs`
// (`mod tests`) — the matrix maps them row by row.
