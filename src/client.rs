use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot, watch};

/// Blocking-command timeout, negotiated in the `init` capabilities (v0 default).
pub const INIT_TIMEOUT_MS: u64 = 30_000;

/// The peer's NDJSON line cap — the sidecar's `MAX_LINE` (sidecar/bridge.mjs)
/// and the Rust peers' (pi-ext `process.rs`). Bug 3 (WP9 review): a line over
/// the cap is rejected with an `{id: null}` parse response the core can never
/// match — sending it stalls the request out the 30 s init timeout and
/// degrades the whole bridge (extension tools lost for the rest of the run,
/// exit 3). `request_inner` refuses such lines here instead: an immediate
/// typed error the callers handle like any failed decision (the peer never
/// sees the line, so the bridge stays healthy).
const MAX_LINE: usize = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Running,
    Degraded,
    Stopped,
}

/// Outcome of a blocking bridge command.
pub enum Decision {
    /// The wire response line (`success`, `data` / `error` are inspectable).
    Response(Value),
    /// No answer (timeout or transport loss): caller resolves to the protocol default.
    Unavailable,
}

/// Bridge state machine per docs/bridge-protocol.md §Error & lifecycle:
/// `Running` after the handshake; `Degraded` on a transport error or an
/// unanswered blocking command (built-ins keep working, extension tools are
/// dropped from the model's tool set, decisions resolve to protocol defaults,
/// writes are dropped and logged, no respawn); `Stopped` on clean shutdown
/// or a failed handshake.
pub struct BridgeClient {
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    state_tx: watch::Sender<State>,
    state_rx: watch::Receiver<State>,
    /// `None` = not exited yet (or no child); `Some(Some(c))` = exited with
    /// code `c`; `Some(None)` = exited WITHOUT a code (killed by a signal).
    /// The double `Option` is the point: a flat `Option<i32>` cannot tell a
    /// signal death (status code `None`) from "still running".
    exit_rx: watch::Receiver<Option<Option<i32>>>,
    /// True once the bridge transitioned Running -> Degraded. `Stopped` is a
    /// later state, so the current state alone cannot tell a degraded run from
    /// a clean one (the exit code must still be 3, not 0/2).
    degraded_seen: Arc<AtomicBool>,
    /// WP-701: provider stream routes, streamId -> event receiver.
    streams: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>>,
    /// The child (WP-1207: a user peer that ignores stdin EOF +
    /// `session_shutdown` is killed at shutdown; `None` once reaped or
    /// when the client has no child).
    child_slot: Arc<tokio::sync::Mutex<Option<Child>>>,
}

impl BridgeClient {
    pub fn connect(
        child: Child,
        tx: mpsc::UnboundedSender<String>,
        mut rx: mpsc::UnboundedReceiver<Value>,
    ) -> (Self, mpsc::UnboundedReceiver<Value>) {
        let (events, events_rx) = mpsc::unbounded_channel::<Value>();
        let (state_tx, state_rx) = watch::channel(State::Stopped);
        let (exit_tx, exit_rx) = watch::channel(None::<Option<i32>>);
        let pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let degraded_seen = Arc::new(AtomicBool::new(false));
        let streams: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Demux: responses correlate strictly by id (a response for an unknown
        // or already-timed-out id is ignored — protocol rule); WP-701 provider
        // stream events route to their attached receiver; everything else is a
        // sidecar→core event.
        let (p, st) = (pending.clone(), state_tx.clone());
        let seen = degraded_seen.clone();
        let stream_routes = streams.clone();
        tokio::spawn(async move {
            while let Some(v) = rx.recv().await {
                match v.get("type").and_then(Value::as_str) {
                    Some("response") => {
                        if let Some(id) = v.get("id").and_then(Value::as_str) {
                            if let Some(w) = p.lock().unwrap().remove(id) {
                                let _ = w.send(v);
                            }
                        }
                    }
                    Some("provider_stream_event") => {
                        if let Some(stream_id) = v.get("streamId").and_then(Value::as_str) {
                            let routed = stream_routes
                                .lock()
                                .unwrap()
                                .get(stream_id)
                                .is_some_and(|tx| tx.send(v.clone()).is_ok());
                            if !routed {
                                crate::corelog::line(&format!("[core] provider_stream_event for unknown or closed stream {stream_id} dropped"));
                            }
                        }
                    }
                    _ => {
                        let _ = events.send(v);
                    }
                }
            }
            Self::degrade(&st, &seen); // stdout EOF: transport error unless already stopped
        });

        // Child exit: an unexpected exit is a transport error; the exit code is
        // recorded so a clean shutdown can be verified. The child stays in
        // `child_slot` (polling `try_wait`) so `child_kill` (the shutdown
        // last resort) can still reach it until it is reaped.
        let child_slot: Arc<tokio::sync::Mutex<Option<Child>>> =
            Arc::new(tokio::sync::Mutex::new(Some(child)));
        let cs = child_slot.clone();
        let st2 = state_tx.clone();
        let seen2 = degraded_seen.clone();
        tokio::spawn(async move {
            let code: Option<Option<i32>> = loop {
                let r = match cs.lock().await.as_mut() {
                    Some(c) => c.try_wait(),
                    None => break None, // already reaped
                };
                match r {
                    // `status.code()` is `None` when the child was killed by
                    // a signal — record the death either way (the outer
                    // `Some` = "exited"), so `wait_exited` resolves instead
                    // of hanging on a signal death.
                    Ok(Some(status)) => break Some(status.code()),
                    Ok(None) => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
                    // unix: Interrupted = "not exited yet" — keep polling.
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    Err(_) => break None,
                }
            };
            let _ = cs.lock().await.take(); // reap (the wait consumed it logically)
            let _ = exit_tx.send_replace(code);
            Self::degrade(&st2, &seen2);
        });

        (
            Self {
                tx,
                pending,
                state_tx,
                state_rx,
                exit_rx,
                degraded_seen,
                streams,
                child_slot,
            },
            events_rx,
        )
    }

    /// WP-1401: a client with no sidecar (spawn failed). Permanently
    /// `Stopped` (protocol: a spawn failure leaves the core stopped — no
    /// extensions, built-ins only); every command drops to its protocol
    /// default and `wait_exited` resolves `None` at once (no child).
    pub fn dead() -> (Self, mpsc::UnboundedReceiver<Value>) {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        drop(rx); // every send fails: writes drop
        let (events, events_rx) = mpsc::unbounded_channel::<Value>();
        drop(events);
        let (state_tx, state_rx) = watch::channel(State::Stopped);
        let (exit_tx, exit_rx) = watch::channel(None::<Option<i32>>);
        drop(exit_tx); // no child: wait_exited resolves None immediately
        (
            Self {
                tx,
                pending: Arc::new(Mutex::new(HashMap::new())),
                state_tx,
                state_rx,
                exit_rx,
                degraded_seen: Arc::new(AtomicBool::new(false)),
                streams: Arc::new(Mutex::new(HashMap::new())),
                child_slot: Arc::new(tokio::sync::Mutex::new(None)),
            },
            events_rx,
        )
    }

    fn degrade(st: &watch::Sender<State>, seen: &AtomicBool) {
        if *st.borrow() == State::Running {
            seen.store(true, Ordering::SeqCst);
            crate::corelog::line("[core] bridge DEGRADED: sidecar transport lost; built-ins continue, extension tools unavailable, no respawn");
            let _ = st.send(State::Degraded);
        }
    }

    /// The bridge was degraded at some point (sidecar crashed mid-run).
    pub fn degraded_seen(&self) -> bool {
        self.degraded_seen.load(Ordering::SeqCst)
    }

    pub fn state(&self) -> State {
        *self.state_rx.borrow()
    }

    pub fn set_running(&self) {
        let _ = self.state_tx.send(State::Running);
    }

    pub fn set_stopped(&self) {
        let _ = self.state_tx.send(State::Stopped);
    }

    /// Blocking command: sends `{id, type, ...payload}`; exactly one response
    /// line matches the id; per-request timeout = the negotiated init timeoutMs.
    pub async fn request(&self, ty: &str, payload: Value) -> Decision {
        if self.state() != State::Running {
            crate::corelog::line(&format!(
                "[core] {ty} dropped (bridge {:?}): protocol default applies",
                self.state()
            ));
            return Decision::Unavailable;
        }
        self.request_inner(ty, payload).await
    }

    /// Handshake command: sent before `ready` (state not yet Running), so it
    /// bypasses the state gate; every other command still goes through `request`.
    pub async fn request_init(&self, ty: &str, payload: Value) -> Decision {
        self.request_inner(ty, payload).await
    }

    async fn request_inner(&self, ty: &str, mut payload: Value) -> Decision {
        let id = uuid::Uuid::new_v4().to_string();
        payload["id"] = json!(id);
        payload["type"] = json!(ty);
        let line = payload.to_string();
        if line.len() > MAX_LINE {
            // Bug 3 (WP9 review): refuse before sending — see MAX_LINE. The
            // peer never sees the line, so no degradation: the caller gets a
            // typed error it handles like any failed decision.
            return Decision::Response(json!({
                "id": id,
                "type": "response",
                "command": ty,
                "success": false,
                "error": format!("command line too long ({} bytes, max {MAX_LINE})", line.len()),
            }));
        }
        let (otx, orx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), otx);
        if self.tx.send(line).is_err() {
            self.pending.lock().unwrap().remove(&id);
            Self::degrade(&self.state_tx, &self.degraded_seen);
            return Decision::Unavailable;
        }
        match tokio::time::timeout(Duration::from_millis(INIT_TIMEOUT_MS), orx).await {
            Ok(Ok(resp)) => Decision::Response(resp),
            // Timeout: blocking command unanswered after the init timeoutMs.
            _ => {
                self.pending.lock().unwrap().remove(&id);
                Self::degrade(&self.state_tx, &self.degraded_seen);
                Decision::Unavailable
            }
        }
    }

    /// Fire-and-forget command line (no response expected). Dropped and logged
    /// in `Degraded`/`Stopped`.
    pub fn fire(&self, line: Value) {
        if self.state() != State::Running {
            crate::corelog::line(&format!(
                "[core] F&F dropped (bridge {:?}): {}",
                self.state(),
                line.get("type").and_then(Value::as_str).unwrap_or("?")
            ));
            return;
        }
        if self.tx.send(line.to_string()).is_err() {
            Self::degrade(&self.state_tx, &self.degraded_seen);
        }
    }

    /// Reply line for a sidecar→core request (tool_call_request,
    /// set_model_request, set_thinking_level_request) or an extension_ui_response.
    pub fn send(&self, line: Value) {
        if self.state() != State::Running {
            crate::corelog::line(&format!(
                "[core] reply dropped (bridge {:?}): {}",
                self.state(),
                line.get("type").and_then(Value::as_str).unwrap_or("?")
            ));
            return;
        }
        self.send_unchecked(line)
    }

    /// Reply that must work before the bridge is `Running`: the sidecar's
    /// load-time `mcp_server_register` forwards arrive right after the
    /// sidecar's `ready`, which the cli task has not turned into the
    /// Running state yet — a state-gated reply would be dropped and the
    /// sidecar would time out a healthy forward. Same transport-failure
    /// handling as `send` (a broken pipe degrades the bridge).
    pub fn send_unchecked(&self, line: Value) {
        if self.tx.send(line.to_string()).is_err() {
            Self::degrade(&self.state_tx, &self.degraded_seen);
        }
    }

    /// WP-701: route `provider_stream_event` lines for `stream_id` to a fresh
    /// receiver. Attach before sending the `provider_stream` request so an
    /// early event cannot be dropped by the demux.
    pub fn attach_stream(&self, stream_id: &str) -> mpsc::UnboundedReceiver<Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.streams
            .lock()
            .unwrap()
            .insert(stream_id.to_string(), tx);
        rx
    }

    /// WP-701: drop the stream route (the turn ended or failed).
    pub fn detach_stream(&self, stream_id: &str) {
        self.streams.lock().unwrap().remove(stream_id);
    }

    /// Resolves once the process has exited: `Some(Some(c))` = exited with
    /// code `c`; `Some(None)` = exited without a code (killed by a signal);
    /// `None` = no child at all (a `dead()` client — resolves at once).
    pub async fn wait_exited(&self) -> Option<Option<i32>> {
        let mut rx = self.exit_rx.clone();
        while rx.borrow().is_none() {
            if rx.changed().await.is_err() {
                break;
            }
        }
        let x = *rx.borrow();
        x
    }

    /// A signal death observed in the shutdown wait: the state was already
    /// `Stopped` (the shutdown marks it before waiting), so the exit task's
    /// `degrade` gate (Running only) never fired. Set the degraded flag
    /// directly so the run keeps the crashed-sidecar semantics (exit 3) —
    /// the old 1:1 cli's rule for a sidecar that dies without a clean exit.
    pub fn note_signal_exit(&self) {
        self.degraded_seen.store(true, Ordering::SeqCst);
    }

    /// WP-1207: kill the peer process (the shutdown last resort for a user
    /// peer that ignored stdin EOF + `session_shutdown`). `Ok(())` also
    /// when the child already exited (nothing to kill).
    pub async fn child_kill(&self) -> std::io::Result<()> {
        let mut c = self.child_slot.lock().await;
        match c.as_mut() {
            Some(ch) => ch.start_kill().map_err(std::io::Error::other),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Bug 3 (WP9 review): a blocking request whose serialized line exceeds
    /// the peer's 1 MB NDJSON cap is refused immediately with a typed error —
    /// before the fix the line went out, the peer rejected it with an
    /// unmatched `{id: null}` response, and the core waited out the 30 s init
    /// timeout and degraded the whole bridge (extension tools lost, exit 3).
    /// The refusal writes nothing to the peer and leaves the bridge Running.
    #[tokio::test]
    async fn oversized_request_line_is_refused_without_stalling() {
        // A child that stays alive (the bridge is Running only while the peer
        // lives; the request itself never reaches it).
        #[cfg(unix)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("sleep");
            c.arg("30");
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "ping -n 31 127.0.0.1 >nul"]);
            c
        };
        let child = cmd.spawn().expect("spawn the dummy peer");
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (_in_tx, in_rx) = mpsc::unbounded_channel::<Value>();
        let (client, _events) = BridgeClient::connect(child, out_tx, in_rx);
        client.set_running();

        let huge =
            json!({"event": {"type": "tool_call", "input": {"code": "x".repeat(1_100_000)}}});
        let started = Instant::now();
        let d = client.request("tool_call", huge).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the oversized request stalled instead of being refused"
        );
        match d {
            Decision::Response(r) => {
                assert_eq!(r.get("success"), Some(&json!(false)));
                let err = r.get("error").and_then(Value::as_str).unwrap_or("");
                assert!(err.contains("too long"), "{err}");
            }
            Decision::Unavailable => panic!("expected the typed refusal, got Unavailable"),
        }
        // Nothing was written to the peer and the bridge is NOT degraded.
        assert!(
            out_rx.try_recv().is_err(),
            "the oversized line was written to the peer"
        );
        assert_eq!(client.state(), State::Running);
        let _ = client.child_kill().await;
    }
}
