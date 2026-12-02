//! N-peer bridge runtime (WP-1207, [ADR 0001](../docs/adr/0001-rust-extensions-as-bridge-subprocesses.md)):
//! generalizes the 1:1 [`BridgeClient`] to N bridge peers — the Node sidecar
//! (peer #0) plus N Rust extension subprocesses — one state machine per peer.
//! The agent loop talks to this runtime (fan-out + decision combination), not
//! to the individual clients.
//!
//! **Architecture order** (decision combination, tool merge, source
//! collisions): the in-core slot → sidecar → user peers in the order the
//! caller registered them (the architecture order). WP-1208 discovery
//! registers them in scan order (project → agent dir → --extension-dir
//! entries, alphabetical within each dir). The in-core slot is where the
//! in-process core extensions (WP-1210) will sit; it is empty today, so
//! the effective order is sidecar → user peers.
//!
//! - Fire-and-forget events fan out to the subscribed peers (per
//!   `ready.events`); `session_shutdown` is sent to EVERY running peer by
//!   `BridgeRuntime::shutdown` (the clean-shutdown contract: the sidecar
//!   exits 0 on it even without a handler, the v6 process runtime does the
//!   same).
//! - Decisions run sequentially in architecture order: the first `block`
//!   wins, the other results are combined in order (per event type); a
//!   Degraded/Stopped peer is skipped and resolves to the protocol default.
//! - Tool merge into the model tool set: a name collision drops the LATER
//!   source's tool + logs a diagnostic (source order = the architecture order).
//! - Per-peer `Degraded`: its tools are dropped (liveness is checked per
//!   call), its decisions resolve to protocol defaults, logged once; the
//!   other peers continue. `Stopped` = process exited or handshake failed.
//!   No respawn. The process exit-code semantics (degraded sidecar → 3) stay
//!   the sidecar's: `BridgeClient::degraded_seen` on peer #0.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::agent::parse_providers;
use crate::client::{BridgeClient, Decision, State};

/// A peer event tagged with its origin peer's index (the per-peer pump).
#[derive(Debug)]
pub struct PeerEvent {
    /// Index into the runtime's peer list (0 = sidecar).
    pub peer: usize,
    pub ev: Value,
}

/// One bridge peer: the per-peer state machine ([`BridgeClient`]) plus the
/// registry state from its `ready` (tools, active set, commands, shortcuts,
/// flags, providers, subscribed events).
pub struct Peer {
    pub client: Arc<BridgeClient>,
    /// The peer's extension path (sidecar entry / user-peer command) — the
    /// diagnostic identity (plus the discovery-order key for user peers).
    pub path: String,
    /// `ready.events` — the event names with ≥1 handler (in wire order).
    events: Mutex<Vec<String>>,
    /// `ready.tools` (replaced by `tools_changed`).
    tools: Mutex<Vec<Value>>,
    /// `ready.activeTools` (replaced by `tools_activated`).
    active: Mutex<Vec<String>>,
    /// `ready.commands`: (name, description) in wire order.
    #[allow(dead_code)] // read by the in-core slot (WP-1210) / CLI surface (WP-1208+)
    commands: Mutex<Vec<(String, String)>>,
    /// `ready.shortcuts`: (lowercased key, entry) in wire order.
    #[allow(dead_code)] // read by the in-core slot (WP-1210) / CLI surface (WP-1208+)
    shortcuts: Mutex<Vec<(String, Value)>>,
    /// `ready.flags` (aggregated by [`BridgeRuntime::flags`]).
    flags: Mutex<Vec<Value>>,
    /// Extension-registered provider models keyed `provider/id`.
    providers: Mutex<std::collections::BTreeMap<String, Value>>,
    /// Running → Degraded/Stopped logged once (no respawn, one-way).
    state_logged: AtomicBool,
    /// The peer's `ready` payload → the cli's per-peer handshake wait.
    ready_tx: Mutex<Option<oneshot::Sender<Value>>>,
    ready_rx: Mutex<Option<oneshot::Receiver<Value>>>,
}

impl Peer {
    fn new(
        client: Arc<BridgeClient>,
        path: String,
        events_rx: mpsc::UnboundedReceiver<Value>,
    ) -> (Self, mpsc::UnboundedReceiver<Value>) {
        let (ready_tx, ready_rx) = oneshot::channel();
        let peer = Self {
            client,
            path,
            events: Mutex::new(Vec::new()),
            tools: Mutex::new(Vec::new()),
            active: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
            shortcuts: Mutex::new(Vec::new()),
            flags: Mutex::new(Vec::new()),
            providers: Mutex::new(std::collections::BTreeMap::new()),
            state_logged: AtomicBool::new(false),
            ready_tx: Mutex::new(Some(ready_tx)),
            ready_rx: Mutex::new(Some(ready_rx)),
        };
        // events_rx is consumed by the runtime's pump (built in
        // `BridgeRuntime::new`); returned so the caller can wire it.
        (peer, events_rx)
    }

    fn subscribed(&self, name: &str) -> bool {
        self.events.lock().unwrap().iter().any(|e| e == name)
    }

    fn running(&self) -> bool {
        self.client.state() == State::Running
    }

    /// The one-time `Running` → `Degraded` log (peer #0 keeps the
    /// `BridgeClient`'s own sidecar line). Gated on the TRANSITION FACT
    /// (`degraded_seen` — set exactly once, on Running→Degraded), not on
    /// the CURRENT state: a peer that degraded and then got `Stopped`
    /// (shutdown) before any observer ran still logs its one line (bug fix:
    /// the state check swallowed the diagnostic on that double transition),
    /// while a peer that never reached `Running` (spawn/handshake failed —
    /// `Stopped`, or shut down clean) never degrades and never logs ("bridge
    /// stopped", as before the refactor). The `state_logged` CAS makes the
    /// line exactly once no matter how many call sites (fan-out, tool-set
    /// reads, decision loops, shutdown) observe the transition.
    fn note_state_change(&self) {
        if !self
            .state_logged
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            if !self.client.degraded_seen() {
                // No Running→Degraded transition yet — release the one-shot
                // slot so a later transition still logs.
                self.state_logged.store(false, Ordering::SeqCst);
                return;
            }
            crate::corelog::line(&format!(
                "[core] bridge peer DEGRADED: {} — its tools are dropped, its decisions resolve to protocol defaults; the other peers continue (no respawn)",
                self.path
            ));
        }
        // Slot already taken: an earlier or concurrent observer handled the
        // transition (logged it, or released the slot) — no second line.
    }

    fn has_tool(&self, name: &str) -> bool {
        self.tools
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.get("name").and_then(Value::as_str) == Some(name))
    }

    /// Apply a `ready` payload (the registry snapshot).
    fn apply_ready(&self, ev: &Value) {
        let empty = Vec::new();
        let events = ev
            .get("events")
            .and_then(Value::as_array)
            .unwrap_or(&empty)
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>();
        self.events.lock().unwrap().clone_from(&events);
        let tools = ev
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // v5 initial active set; pre-v5 peers (should not happen, protocol
        // is lockstep) fall back to all active.
        let initial_active = ev
            .get("activeTools")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| {
                tools
                    .iter()
                    .filter_map(|t| t.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            });
        self.tools.lock().unwrap().clone_from(&tools);
        self.active.lock().unwrap().clone_from(&initial_active);
        self.commands.lock().unwrap().clone_from(
            &ev.get("commands")
                .and_then(Value::as_array)
                .unwrap_or(&empty)
                .iter()
                .map(|c| {
                    (
                        c.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        c.get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    )
                })
                .collect::<Vec<_>>(),
        );
        self.shortcuts.lock().unwrap().clone_from(
            &ev.get("shortcuts")
                .and_then(Value::as_array)
                .unwrap_or(&empty)
                .iter()
                .filter_map(|s| {
                    s.get("key")
                        .and_then(Value::as_str)
                        .map(|k| (k.to_lowercase(), s.clone()))
                })
                .collect::<Vec<_>>(),
        );
        self.flags
            .lock()
            .unwrap()
            .clone_from(ev.get("flags").and_then(Value::as_array).unwrap_or(&empty));
        *self.providers.lock().unwrap() = parse_providers(ev);
    }

    /// `tools_changed`: replace the tool set (protocol: the core replaces
    /// its extension tool set from the payload), prune stale active names.
    fn apply_tools_changed(&self, ev: &Value) {
        let next = ev
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.tools.lock().unwrap().clone_from(&next);
        let known: Vec<&str> = next
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();
        self.active
            .lock()
            .unwrap()
            .retain(|a| known.contains(&a.as_str()));
    }

    /// `tools_activated`: replace the active set.
    fn apply_tools_activated(&self, ev: &Value) {
        let names: Vec<String> = ev
            .get("active")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        self.active.lock().unwrap().clone_from(&names);
    }

    /// `providers_changed`: replace the provider registry.
    fn apply_providers_changed(&self, ev: &Value) {
        *self.providers.lock().unwrap() = parse_providers(ev);
    }

    /// The peer's `ready` once the cli's handshake wait takes the receiver
    /// (WP-1207 tests + WP-1208's per-peer spawn wait).
    #[cfg_attr(not(test), allow(dead_code))]
    fn take_ready_rx(&self) -> Option<oneshot::Receiver<Value>> {
        self.ready_rx.lock().unwrap().take()
    }
}

/// The N-peer set: `peers[0]` = the sidecar, the rest = the user peers in
/// the order the caller registered them (the architecture order; WP-1208's
/// discovery registers them in scan order).
pub struct BridgeRuntime {
    peers: Vec<Arc<Peer>>,
    /// Collision diagnostics logged once per (tool name, losing path).
    collisions: Mutex<HashSet<(String, String)>>,
    /// Dialog id → origin peer (the TUI answers without the tag).
    ui_routes: Mutex<HashMap<String, usize>>,
    /// Pane id → origin peer (the TUI's pane_key goes back to the opener).
    pane_routes: Mutex<HashMap<String, usize>>,
    /// The session has started (the cli marks it at the startup
    /// `session_start` fan-out point, sidecar available or not). A peer
    /// whose `ready` arrives AFTER this got the late-handshake catch-up in
    /// `on_ready` (a `session_start` resend — the startup fan-out already
    /// happened, so without it the peer's handlers would run half-
    /// initialized: no session context).
    session_started: AtomicBool,
}

impl BridgeRuntime {
    /// Build the runtime + start the per-peer event pumps.
    ///
    /// `sidecar` = peer #0 (its `events_rx` from `BridgeClient::connect` /
    /// `::dead`); `user_peers` = (client, events_rx, path) in the
    /// architecture order (WP-1208 discovery = scan order: project → agent
    /// → CLI, alphabetical within each dir). Returns (runtime, tagged
    /// event stream, the sidecar's `ready` receiver).
    pub fn new(
        sidecar: Arc<BridgeClient>,
        sidecar_events: mpsc::UnboundedReceiver<Value>,
        sidecar_path: String,
        user_peers: Vec<(Arc<BridgeClient>, mpsc::UnboundedReceiver<Value>, String)>,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<PeerEvent>,
        oneshot::Receiver<Value>,
    ) {
        let (ready_tx, ready_rx) = oneshot::channel();
        let (tx, events) = mpsc::unbounded_channel::<PeerEvent>();
        let mut peers: Vec<Arc<Peer>> = Vec::new();
        {
            let (p, rx) = Peer::new(sidecar, sidecar_path, sidecar_events);
            *p.ready_tx.lock().unwrap() = Some(ready_tx);
            peers.push(Arc::new(p));
            let (i, pump_tx) = (0usize, tx.clone());
            pump(i, rx, pump_tx);
        }
        for (client, events_rx, path) in user_peers {
            let (p, rx) = Peer::new(client, path, events_rx);
            let i = peers.len();
            peers.push(Arc::new(p));
            pump(i, rx, tx.clone());
        }
        drop(tx);
        (
            Self {
                peers,
                collisions: Mutex::new(HashSet::new()),
                ui_routes: Mutex::new(HashMap::new()),
                pane_routes: Mutex::new(HashMap::new()),
                session_started: AtomicBool::new(false),
            },
            events,
            ready_rx,
        )
    }

    /// The session has started (the cli marks it once the startup
    /// `session_start` fan-out point is passed — sidecar available or not).
    /// A peer whose `ready` arrives after the mark gets the `session_start`
    /// catch-up in `on_ready` (bug fix: a late handshake no longer activates
    /// a peer mid-run that never saw `session_start`).
    pub fn mark_session_started(&self) {
        self.session_started.store(true, Ordering::SeqCst);
    }

    /// The sidecar's client (peer #0) — the cli's shutdown/exit-code path.
    pub fn sidecar_client(&self) -> Arc<BridgeClient> {
        Arc::clone(&self.peers[0].client)
    }

    /// The sidecar's subscribed event names (startup log).
    pub fn sidecar_events(&self) -> Vec<String> {
        let mut v = self.peers[0].events.lock().unwrap().clone();
        v.sort();
        v
    }

    /// The per-peer `ready` receiver (the cli's handshake wait).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn take_peer_ready_rx(&self, peer: usize) -> Option<oneshot::Receiver<Value>> {
        self.peers[peer].take_ready_rx()
    }

    /// A peer's client by index (the WP-1207 tests kill peer #1 mid-session;
    /// WP-1208's discovery will use it too).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn peer_client(&self, peer: usize) -> Arc<BridgeClient> {
        Arc::clone(&self.peers[peer].client)
    }

    /// Apply a `ready` from the tagged event stream.
    pub fn on_ready(&self, peer: usize, ev: &Value) {
        let p = &self.peers[peer];
        p.apply_ready(ev);
        // Handshake complete: the peer is live (the cli used to flip the
        // sidecar to Running after the ready wait — same moment).
        p.client.set_running();
        // Late handshake: the session already started, so the startup
        // `session_start` fan-out happened before this peer existed — send
        // it the SAME line an early peer got (the minimal catch-up; the v6
        // peer records its session context from `session_start`). Skipped
        // for peers without a `session_start` handler (the dispatch would
        // ignore it anyway).
        if self.session_started.load(Ordering::SeqCst) && p.subscribed("session_start") {
            crate::corelog::line(&format!(
                "[core] session_start catch-up sent to {} (late ready)",
                p.path
            ));
            p.client.fire(
                json!({"type":"session_start","event":{"type":"session_start","reason":"startup"}}),
            );
        }
        if peer == 0 {
            // The sidecar line (unchanged): extensions, tools, events.
            crate::corelog::line(&format!(
                "[core] ready: {} extension(s), {} extension tool(s), events: {names:?}",
                ev.get("extensions")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0),
                p.tools.lock().unwrap().len(),
                names = p.events.lock().unwrap()
            ));
            if let Some(tx) = p.ready_tx.lock().unwrap().take() {
                let _ = tx.send(ev.clone());
            }
        } else {
            crate::corelog::line(&format!(
                "[core] ready (peer {}): {} extension tool(s), events: {:?}",
                p.path,
                p.tools.lock().unwrap().len(),
                p.events.lock().unwrap()
            ));
            for d in ev
                .get("shortcutDiagnostics")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(m) = d.as_str() {
                    crate::corelog::line(&format!("[core] {m}"));
                }
            }
            if let Some(tx) = p.ready_tx.lock().unwrap().take() {
                let _ = tx.send(ev.clone());
            }
        }
    }

    /// `tools_changed` from the tagged event stream.
    pub fn on_tools_changed(&self, peer: usize, ev: &Value) {
        let p = &self.peers[peer];
        let n = ev
            .get("tools")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        if peer == 0 {
            crate::corelog::line(&format!("[core] tools_changed: {n} extension tool(s)"));
        } else {
            crate::corelog::line(&format!(
                "[core] tools_changed (peer {}): {n} extension tool(s)",
                p.path
            ));
        }
        p.apply_tools_changed(ev);
    }

    /// `tools_activated` from the tagged event stream.
    pub fn on_tools_activated(&self, peer: usize, ev: &Value) {
        let p = &self.peers[peer];
        let n = ev
            .get("active")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        if peer == 0 {
            crate::corelog::line(&format!("[core] tools_activated: {n} tool(s) active"));
        } else {
            crate::corelog::line(&format!(
                "[core] tools_activated (peer {}): {n} tool(s) active",
                p.path
            ));
        }
        p.apply_tools_activated(ev);
    }

    /// `providers_changed` from the tagged event stream.
    pub fn on_providers_changed(&self, peer: usize, ev: &Value) {
        let p = &self.peers[peer];
        let next = parse_providers(ev);
        if peer == 0 {
            crate::corelog::line(&format!(
                "[core] providers_changed: {} extension model(s)",
                next.len()
            ));
        } else {
            crate::corelog::line(&format!(
                "[core] providers_changed (peer {}): {} extension model(s)",
                p.path,
                next.len()
            ));
        }
        p.apply_providers_changed(ev);
    }

    /// Any peer subscribed the event (the agent loop's send gate — no state
    /// check: a degraded peer's own state gate drops the write and logs it,
    /// exactly as the 1:1 client did).
    pub fn any_subscribed(&self, name: &str) -> bool {
        self.peers.iter().any(|p| p.subscribed(name))
    }

    /// Fire-and-forget fan-out to the subscribed peers.
    pub fn fan_out(&self, line: Value) {
        let ty = line.get("type").and_then(Value::as_str).unwrap_or("");
        for p in &self.peers {
            p.note_state_change();
            if p.subscribed(ty) {
                p.client.fire(line.clone());
                // A broken write degrades the peer mid-send (the state flip
                // may still be pending) — observe the transition here.
                p.note_state_change();
            }
        }
    }

    /// The model-visible extension tool set: the peers' ACTIVE tools merged
    /// in architecture order (sidecar → user peers), a name collision drops
    /// the LATER source's tool + logs a diagnostic (once per collision).
    /// Degraded/Stopped peers contribute nothing (their tools are dropped).
    pub fn model_tools(&self) -> Vec<Value> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for p in &self.peers {
            p.note_state_change();
            if !p.running() {
                continue;
            }
            let tools = p.tools.lock().unwrap();
            let active = p.active.lock().unwrap();
            for t in tools.iter() {
                let Some(name) = t.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !active.iter().any(|a| a.as_str() == name) {
                    continue;
                }
                if !seen.insert(name.to_string()) {
                    let key = (name.to_string(), p.path.clone());
                    if self.collisions.lock().unwrap().insert(key) {
                        crate::corelog::line(&format!(
                            "[core] tool collision: '{name}' from {} dropped (an earlier source owns it)",
                            p.path
                        ));
                    }
                    continue;
                }
                out.push(t.clone());
            }
        }
        out
    }

    /// True when the tool is registered by ANY peer, healthy or not (the
    /// "was in the model's tool set, now dropped" check — the degraded
    /// error result instead of a model-script abort).
    pub fn known_tool(&self, name: &str) -> bool {
        self.peers.iter().any(|p| p.has_tool(name))
    }

    /// The peer that OWNS the tool (a running one; the architecture order).
    pub fn tool_owner(&self, name: &str) -> Option<usize> {
        self.peers
            .iter()
            .position(|p| p.running() && p.has_tool(name))
    }

    /// The peer that registered the provider model `provider/id`.
    pub fn model_owner(&self, model: &Value) -> Option<usize> {
        let key = Self::model_key(model);
        self.peers
            .iter()
            .position(|p| p.running() && p.providers.lock().unwrap().contains_key(&key))
    }

    /// The aggregated extension-registered provider models (architecture
    /// order; first source wins a `provider/id` collision).
    pub fn ext_models(&self) -> std::collections::BTreeMap<String, Value> {
        let mut out = std::collections::BTreeMap::new();
        for p in &self.peers {
            for (k, v) in p.providers.lock().unwrap().iter() {
                out.entry(k.clone()).or_insert(v.clone());
            }
        }
        out
    }

    /// The aggregated extension-registered flags (the sixth category of the
    /// WP-1207 scope): the peers' `ready.flags` in architecture order
    /// (sidecar → user peers, each in its wire order). A flag-name
    /// collision: the EARLIER source wins, the later one is dropped +
    /// logged once (the tool-collision rule's direction). Like
    /// `ext_models`, this is the peer set's registered state (no liveness
    /// filter). No core consumer yet (the sidecar registers flags on the
    /// wire today; the cli/TUI surface lands with WP-1208+) — the WP-1207
    /// tests drive it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn flags(&self) -> Vec<Value> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for p in &self.peers {
            let flags = p.flags.lock().unwrap();
            for f in flags.iter() {
                let Some(name) = f.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !seen.insert(name.to_string()) {
                    let key = (format!("flag:{name}"), p.path.clone());
                    if self.collisions.lock().unwrap().insert(key) {
                        crate::corelog::line(&format!(
                            "[core] flag collision: '{name}' from {} dropped (an earlier source owns it)",
                            p.path
                        ));
                    }
                    continue;
                }
                out.push(f.clone());
            }
        }
        out
    }

    fn model_key(model: &Value) -> String {
        let p = model.get("provider").and_then(Value::as_str).unwrap_or("");
        let id = model.get("id").and_then(Value::as_str).unwrap_or("");
        format!("{p}/{id}")
    }

    fn command_owner(&self, name: &str) -> Option<usize> {
        self.peers
            .iter()
            .position(|p| p.running() && p.commands.lock().unwrap().iter().any(|(n, _)| n == name))
    }

    fn shortcut_owner(&self, key: &str) -> Option<usize> {
        let key = key.to_lowercase();
        self.peers
            .iter()
            .position(|p| p.running() && p.shortcuts.lock().unwrap().iter().any(|(k, _)| k == &key))
    }

    /// Req/resp command routed to the OWNING peer (the protocol's
    /// `command` / `shortcut` / `extension_tool_call` / `provider_stream`);
    /// no owner → the sidecar's typed error (identical wording) or
    /// Unavailable for the provider stream.
    pub async fn request(&self, ty: &str, payload: Value) -> Decision {
        let owner = match ty {
            "command" => {
                self.command_owner(payload.get("name").and_then(Value::as_str).unwrap_or(""))
            }
            "shortcut" => {
                self.shortcut_owner(payload.get("key").and_then(Value::as_str).unwrap_or(""))
            }
            "extension_tool_call" => self.tool_owner(
                payload
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            ),
            "provider_stream" => self.model_owner(payload.get("model").unwrap_or(&Value::Null)),
            _ => Some(0),
        };
        match owner {
            Some(i) => {
                let d = self.peers[i].client.request(ty, payload).await;
                // A timed-out / failed request degrades the owning peer
                // mid-call — observe the transition (one DEGRADED line).
                self.peers[i].note_state_change();
                d
            }
            None => match ty {
                "command" => Decision::Response(error_response(
                    ty,
                    &payload,
                    &format!(
                        "Unknown command: {}",
                        payload.get("name").and_then(Value::as_str).unwrap_or("")
                    ),
                )),
                "shortcut" => Decision::Response(error_response(
                    ty,
                    &payload,
                    &format!(
                        "No extension shortcut for key: {}",
                        payload.get("key").and_then(Value::as_str).unwrap_or("")
                    ),
                )),
                "extension_tool_call" => Decision::Response(error_response(
                    ty,
                    &payload,
                    &format!(
                        "Unknown extension tool: {}",
                        payload
                            .get("toolName")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    ),
                )),
                _ => Decision::Unavailable,
            },
        }
    }

    /// Reply to a peer→core request (`tool_call_request`,
    /// `set_model_request`, `set_thinking_level_request`,
    /// `mcp_server_register`, dialogs, panes).
    pub fn send_to(&self, peer: usize, line: Value) {
        self.peers[peer].client.send(line)
    }

    /// Pre-`Running` reply (the load-time `mcp_server_register` forwards
    /// arrive right after the peer's `ready`, before the cli turned the
    /// peer Running — the state-gated reply would be dropped).
    pub fn send_unchecked_to(&self, peer: usize, line: Value) {
        self.peers[peer].client.send_unchecked(line)
    }

    /// Register a dialog's origin peer (the TUI answers without the tag).
    pub fn note_ui(&self, id: &str, peer: usize) {
        self.ui_routes.lock().unwrap().insert(id.to_string(), peer);
    }

    /// Route a dialog answer to its origin peer.
    pub fn send_ui_response(&self, id: &str, response: Value) {
        match self.ui_routes.lock().unwrap().remove(id) {
            Some(peer) => self.send_to(peer, response),
            None => crate::corelog::line(&format!(
                "[core] ui response for unknown or closed dialog {id} dropped"
            )),
        }
    }

    /// Register a pane's origin peer.
    pub fn note_pane(&self, id: &str, peer: usize) {
        self.pane_routes
            .lock()
            .unwrap()
            .insert(id.to_string(), peer);
    }

    /// Forget a closed pane's route.
    pub fn forget_pane(&self, id: &str) {
        self.pane_routes.lock().unwrap().remove(id);
    }

    /// Route a `pane_key` to the pane's origin peer.
    pub fn send_pane_key(&self, key: Value) {
        let id = key.get("id").and_then(Value::as_str).unwrap_or("");
        match self.pane_routes.lock().unwrap().get(id) {
            Some(&peer) => self.send_to(peer, key),
            None => crate::corelog::line(&format!("[core] pane_key for unknown pane {id} dropped")),
        }
    }

    /// Route a `provider_stream` attachment to the model's owning peer.
    /// Attach before sending the request (an early event cannot be dropped).
    pub fn attach_stream(
        &self,
        stream_id: &str,
        model: &Value,
    ) -> Option<mpsc::UnboundedReceiver<Value>> {
        let i = self.model_owner(model)?;
        Some(self.peers[i].client.attach_stream(stream_id))
    }

    /// Drop the stream route (idempotent on every peer).
    pub fn detach_stream(&self, stream_id: &str) {
        for p in &self.peers {
            p.client.detach_stream(stream_id);
        }
    }

    /// Blocking decision combined across the peers in architecture order
    /// (the in-core slot is first and empty until WP-1210): the first
    /// `block` wins, the other results are combined in order. A
    /// Degraded/Stopped peer is skipped (protocol default). The response is
    /// the combined `data` in the wire's response shape; `Unavailable` when
    /// no peer answered (all skipped).
    pub async fn decision(&self, ty: &str, payload: Value) -> Decision {
        match ty {
            "tool_call" => self.decision_tool_call(payload).await,
            "tool_result" => self.decision_tool_result(payload).await,
            "context_with_system" => self.decision_context(payload).await,
            "input" => self.decision_input(payload).await,
            "before_agent_start" => self.decision_before_agent_start(payload).await,
            // First non-null result wins (the run uses it verbatim).
            "user_bash" | "session_before_compact" => {
                self.decision_first_non_null(ty, payload).await
            }
            // Not a catalog decision event: single round-trip to the first
            // running peer (sidecar when alive).
            other => {
                let Some(i) = self.peers.iter().position(|p| p.running()) else {
                    return Decision::Unavailable;
                };
                self.peers[i].client.request(other, payload).await
            }
        }
    }

    /// Run one decision line against a peer; `None` = skipped (not running)
    /// or an error answer (logged; the protocol default applies),
    /// `Some(data)` = a successful answer (`Null` data = the peer returned
    /// no data — still a successful answer).
    async fn peer_decision(&self, p: &Peer, ty: &str, line: Value) -> Option<Value> {
        if !p.running() {
            return None;
        }
        let outcome = match p.client.request(ty, line).await {
            Decision::Response(r) if r.get("success") == Some(&json!(true)) => {
                Some(r.get("data").cloned().unwrap_or(Value::Null))
            }
            Decision::Response(r) => {
                crate::corelog::line(&format!(
                    "[core] {ty} decision error from {}: {}",
                    p.path,
                    r.get("error").and_then(Value::as_str).unwrap_or("?")
                ));
                None
            }
            Decision::Unavailable => None,
        };
        // A request that times out or fails its write DEGRADES the peer
        // mid-call — the loop's pre-call observation missed that transition.
        // Observe it here so the one DEGRADED line does not wait for the
        // next unrelated call site.
        p.note_state_change();
        outcome
    }

    /// `tool_call`: thread the FINAL input through the peers in order; the
    /// first `block` wins (short-circuit — the later peers are not asked),
    /// the non-blocking results' input mutations chain (each peer sees the
    /// previous peer's final input).
    async fn decision_tool_call(&self, payload: Value) -> Decision {
        let mut input = payload
            .pointer("/event/input")
            .cloned()
            .unwrap_or(Value::Null);
        let mut answers: Vec<Value> = Vec::new();
        for p in &self.peers {
            p.note_state_change();
            let mut line = payload.clone();
            if let Some(e) = line.get_mut("event") {
                e["input"] = input.clone();
            }
            if let Some(data) = self.peer_decision(p, "tool_call", line).await {
                if data.pointer("/result/block").and_then(Value::as_bool) == Some(true) {
                    // First block wins: the later peers are not asked.
                    return Decision::Response(envelope("tool_call", &payload, &data, true));
                }
                if let Some(next) = data.get("input").filter(|v| v.is_object()) {
                    input = next.clone();
                }
                answers.push(data);
            }
        }
        Self::combine("tool_call", &payload, answers, |datas| {
            // The first non-null result is kept (a peer's `terminate` /
            // reason survives the merge); `input` is the threaded final one.
            let result = datas
                .iter()
                .find_map(|d| d.get("result").cloned())
                .filter(|r| !r.is_null())
                .unwrap_or(Value::Null);
            let mut out = serde_json::Map::new();
            out.insert("result".into(), result);
            out.insert("input".into(), input.clone());
            Value::Object(out)
        })
    }

    /// `tool_result`: chain the partial mutations in order (field-level,
    /// the later peer wins a field); all-null → null.
    async fn decision_tool_result(&self, payload: Value) -> Decision {
        let answers = self.collect_answers("tool_result", payload.clone()).await;
        Self::combine("tool_result", &payload, answers, |datas| {
            let mut acc = Value::Null;
            for d in datas {
                if !d.is_null() {
                    match (&mut acc, d) {
                        (Value::Null, d) => acc = d.clone(),
                        (Value::Object(a), Value::Object(b)) => {
                            for (k, v) in b {
                                a.insert(k.clone(), v.clone());
                            }
                        }
                        _ => acc = d.clone(),
                    }
                }
            }
            acc
        })
    }

    /// `context_with_system`: thread the conversation (each peer sees the
    /// previous peer's returned array); the final array is the combined
    /// result, null when no peer returned one.
    async fn decision_context(&self, payload: Value) -> Decision {
        let mut convo = payload
            .pointer("/event/messages")
            .cloned()
            .unwrap_or(Value::Null);
        let mut answers: Vec<Value> = Vec::new();
        for p in &self.peers {
            p.note_state_change();
            let mut line = payload.clone();
            if let Some(e) = line.get_mut("event") {
                e["messages"] = convo.clone();
            }
            if let Some(data) = self.peer_decision(p, "context_with_system", line).await {
                if data.is_array() {
                    convo = data.clone();
                }
                answers.push(data);
            }
        }
        Self::combine("context_with_system", &payload, answers, |datas| {
            datas
                .iter()
                .rev()
                .find(|d| d.is_array())
                .cloned()
                .unwrap_or(Value::Null)
        })
    }

    /// `input`: transforms chain (each peer sees the previous peer's final
    /// text — the upstream `emitInput` rule, `runner.ts:1532`); the first
    /// `action: "handled"` short-circuits (the later peers are not asked).
    /// A peer's null / no-op answer contributes NOTHING — it must not erase
    /// an earlier peer's transform or the handled marker (bug fix: the old
    /// combine took the LAST answer, so a later null/`continue` overwrote an
    /// earlier transform). The combined result (≥2 successful answers) is
    /// built the way upstream builds its single result: `handled` → that
    /// data; a transform applied → `{ action: "transform", text: <final
    /// threaded text> }`; else `{ action: "continue" }`. ONE successful
    /// answer passes through verbatim (`combine`'s 1-answer branch — the
    /// single-peer n=1 behavior, byte for byte).
    async fn decision_input(&self, payload: Value) -> Decision {
        let mut text = payload
            .pointer("/event/text")
            .cloned()
            .unwrap_or(Value::Null);
        let mut transformed = false;
        let mut answers: Vec<Value> = Vec::new();
        for p in &self.peers {
            p.note_state_change();
            let mut line = payload.clone();
            if let Some(e) = line.get_mut("event") {
                e["text"] = text.clone();
            }
            if let Some(data) = self.peer_decision(p, "input", line).await {
                match data.get("action").and_then(Value::as_str) {
                    Some("handled") => {
                        // First handled wins: the later peers are not asked.
                        answers.push(data);
                        break;
                    }
                    Some("transform") => {
                        if let Some(t) = data.get("text").and_then(Value::as_str) {
                            text = json!(t);
                            transformed = true;
                        }
                    }
                    // null / continue (no-op): the peer contributes nothing
                    // to the chained text — but it is still a successful
                    // answer (it participates in the combine count).
                    _ => {}
                }
                answers.push(data);
            }
        }
        Self::combine("input", &payload, answers, move |datas| {
            // The first handled (the loop breaks on it, so at most one and
            // always present only when it won) wins verbatim.
            if let Some(handled) = datas
                .iter()
                .find(|d| d.get("action").and_then(Value::as_str) == Some("handled"))
            {
                return handled.clone();
            }
            if transformed {
                json!({ "action": "transform", "text": text })
            } else {
                json!({ "action": "continue" })
            }
        })
    }

    /// `before_agent_start`: the custom messages concatenate in order; the
    /// returned `systemPrompt` threads (each peer sees the previous peer's
    /// final prompt, the last returned one wins).
    async fn decision_before_agent_start(&self, payload: Value) -> Decision {
        let mut prompt = payload
            .get("systemPrompt")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut messages: Vec<Value> = Vec::new();
        let mut answers: Vec<Value> = Vec::new();
        for p in &self.peers {
            p.note_state_change();
            let mut line = payload.clone();
            if let Some(sp) = &prompt {
                line["systemPrompt"] = json!(sp);
            }
            if let Some(data) = self.peer_decision(p, "before_agent_start", line).await {
                if let Some(ms) = data.get("messages").and_then(Value::as_array) {
                    messages.extend(ms.iter().cloned());
                }
                if let Some(sp) = data.get("systemPrompt").and_then(Value::as_str) {
                    prompt = Some(sp.to_string());
                }
                answers.push(data);
            }
        }
        Self::combine("before_agent_start", &payload, answers, |datas| {
            let mut out = serde_json::Map::new();
            if !messages.is_empty() {
                out.insert("messages".into(), Value::Array(messages));
            }
            let mut changed = false;
            for d in datas {
                if let Some(sp) = d.get("systemPrompt").and_then(Value::as_str) {
                    out.insert("systemPrompt".into(), json!(sp));
                    changed = true;
                }
            }
            // No contribution at all: null (the single-peer fast path is
            // preserved verbatim by `combine` — this arm only runs with
            // ≥2 successful answers).
            if out.is_empty() && !changed {
                Value::Null
            } else {
                Value::Object(out)
            }
        })
    }

    /// `user_bash` / `session_before_compact`: the first non-null result
    /// wins (a run uses it verbatim).
    async fn decision_first_non_null(&self, ty: &str, payload: Value) -> Decision {
        let answers = self.collect_answers(ty, payload.clone()).await;
        Self::combine(ty, &payload, answers, |datas| {
            datas
                .iter()
                .find(|d| !d.is_null())
                .cloned()
                .unwrap_or(Value::Null)
        })
    }

    /// Run the same line against every running peer in order, collecting
    /// the successful `data` answers (skipped peers contribute nothing).
    async fn collect_answers(&self, ty: &str, payload: Value) -> Vec<Value> {
        let mut answers = Vec::new();
        for p in &self.peers {
            p.note_state_change();
            if let Some(data) = self.peer_decision(p, ty, payload.clone()).await {
                answers.push(data);
            }
        }
        answers
    }

    /// Wrap the combined answers in the wire response shape. ONE successful
    /// answer passes through verbatim (the 1:1 sidecar behavior, byte for
    /// byte); several are combined; none → Unavailable (the caller resolves
    /// to the protocol default, as today).
    fn combine(
        command: &str,
        payload: &Value,
        answers: Vec<Value>,
        combine: impl FnOnce(&[Value]) -> Value,
    ) -> Decision {
        match answers.len() {
            0 => Decision::Unavailable,
            1 => Decision::Response(envelope(command, payload, &answers[0], true)),
            _ => Decision::Response(envelope(command, payload, &combine(&answers), false)),
        }
    }
}

/// The wire response line for a combined decision (the `id` is the request's
/// when it carried one, a fresh one otherwise). `verbatim` = pass the data
/// through unchanged (the single-answer case).
fn envelope(command: &str, payload: &Value, data: &Value, verbatim: bool) -> Value {
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut r = json!({"id": id, "type": "response", "command": command, "success": true});
    let data = if verbatim && data.is_null() {
        Value::Null
    } else {
        data.clone()
    };
    if !data.is_null() {
        r["data"] = data;
    }
    r
}

/// The no-owner typed error (the sidecar's exact wording).
fn error_response(command: &str, payload: &Value, error: &str) -> Value {
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    json!({"id": id, "type": "response", "command": command, "success": false, "error": error})
}

/// One peer's stdout pump: tag its events with the peer index and forward
/// them to the shared (tagged) event stream.
fn pump(peer: usize, mut rx: mpsc::UnboundedReceiver<Value>, tx: mpsc::UnboundedSender<PeerEvent>) {
    tokio::spawn(async move {
        while let Some(v) = rx.recv().await {
            if tx.send(PeerEvent { peer, ev: v }).is_err() {
                break;
            }
        }
    });
}

impl BridgeRuntime {
    /// Clean shutdown of ALL peers (the cli's exit path). The sidecar's
    /// semantics are byte-identical to the 1:1 client's: `session_shutdown`
    /// to a running sidecar, mark stopped, wait 10 s, record a non-zero
    /// exit (or the hang) in `fail` — and the exit code is waited for and
    /// checked ONLY when the sidecar reached `Running` (the old cli's exact
    /// gate). A sidecar that died mid-handshake (state Stopped) never gets
    /// its exit code read: the run continues with built-ins and the process
    /// exits 0 (WP-1401/E3S1); a mid-run crash still exits 3 via
    /// `degraded_seen`. User peers get the same handshake but their exit
    /// never touches `fail` (crash isolation — the run's code reflects the
    /// sidecar only); a user peer still running after its wait is killed
    /// (no respawn).
    pub async fn shutdown(&self, fail: &Mutex<Option<String>>) {
        for (i, p) in self.peers.iter().enumerate() {
            // The run is ending: a mid-run death that no earlier call site
            // observed still gets its one DEGRADED line here (the diagnostic
            // is total — every Running→Degraded logs exactly once).
            p.note_state_change();
            let running = p.client.state() == State::Running;
            if running {
                p.client.fire(json!({"type":"session_shutdown","event":{"type":"session_shutdown","reason":"quit"}}));
            }
            p.client.set_stopped();
            if i == 0 {
                // Sidecar: the original 10 s budget (its exit code is part
                // of the run's outcome) — pre-Running peers skip the wait
                // entirely (the exact old behavior).
                if !running {
                    continue;
                }
                match tokio::time::timeout(Duration::from_secs(10), p.client.wait_exited()).await {
                    Ok(Some(Some(0))) => {}
                    Ok(Some(Some(c))) => {
                        fail.lock()
                            .unwrap()
                            .get_or_insert(format!("sidecar exited with {c} during shutdown"));
                    }
                    // Signal death (no exit code): the old 1:1 cli's
                    // exit-code rule for a sidecar that dies without a clean
                    // exit — the crashed-sidecar (degraded) semantics apply
                    // (run exits 3 via `degraded_seen`), not a clean exit and
                    // not a shutdown failure. (Before the fix this arm was
                    // `Ok(None) => unreachable!`: a signal death made
                    // `wait_exited` hang the full 10 s and report a
                    // misleading "did not exit" failure instead.)
                    Ok(Some(None)) => {
                        crate::corelog::line(
                            "[core] sidecar killed by a signal during shutdown (no exit code)",
                        );
                        p.client.note_signal_exit();
                    }
                    // `None` = no child at all (a `dead()` client) — those
                    // never reached `Running`, so the pre-Running gate above
                    // skips the wait and this arm is unreachable for them.
                    Ok(None) => unreachable!("wait_exited resolves Some for a child that exits; a childless client is never waited on"),
                    Err(_) => {
                        crate::corelog::line(
                            "[core] sidecar did not exit 10s after session_shutdown",
                        );
                        fail.lock()
                            .unwrap()
                            .get_or_insert("sidecar did not exit after session_shutdown".into());
                    }
                }
                continue;
            }
            // User peers: the exit never touches `fail`.
            let code =
                match tokio::time::timeout(Duration::from_secs(5), p.client.wait_exited()).await {
                    Ok(c) => c,
                    Err(_) => {
                        crate::corelog::line(&format!(
                            "[core] peer did not exit after session_shutdown ({}); killing",
                            p.path
                        ));
                        if let Err(e) = p.client.child_kill().await {
                            crate::corelog::line(&format!("[core] killing peer {}: {e}", p.path));
                        }
                        continue;
                    }
                };
            match code {
                Some(Some(0)) => {}
                Some(Some(c)) => crate::corelog::line(&format!(
                    "[core] peer {} exited with {} (run outcome unaffected)",
                    p.path, c
                )),
                // Signal death: the peer's crash never touches the run's
                // outcome either (crash isolation) — logged, nothing more.
                Some(None) => crate::corelog::line(&format!(
                    "[core] peer killed by a signal ({}); run outcome unaffected",
                    p.path
                )),
                None => {} // no child (spawn failed) — nothing to report
            }
        }
    }

    /// The sidecar's degraded flag (exit-code semantics, unchanged).
    pub fn sidecar_degraded_seen(&self) -> bool {
        self.peers[0].client.degraded_seen()
    }
}

#[cfg(test)]
mod tests {
    //! WP-1207 acceptance: sidecar + N fake v6 peers (the protocol shape of
    //! Rust extension subprocesses, ADR 0001) in one runtime, incl. killing
    //! one peer mid-session. Discovery is WP-1208 — the peers here are
    //! explicit (the runtime's documented spawn seam).

    use super::*;
    use std::process::Stdio;

    /// Serializes the in-crate tests that route `corelog` to a file (the
    /// sink is process-global; only one test may own it at a time). Other
    /// tests' lines may still land in the file — the per-peer needles are
    /// unique names, so they are filtered out by the counts. (A `tokio`
    /// mutex: the guard is held across the test's await points.)
    static CORELOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Count the per-peer DEGRADED diagnostic lines for one peer's path in
    /// a captured `corelog` file (bug #4: the diagnostic must be total —
    /// exactly one per Running→Degraded transition).
    fn count_peer_degraded_lines(path: &std::path::Path, peer_path: &str) -> usize {
        let needle = format!("bridge peer DEGRADED: {peer_path}");
        std::fs::read_to_string(path)
            .map(|s| s.lines().filter(|l| l.contains(&needle)).count())
            .unwrap_or(0)
    }

    async fn wait_state(client: &BridgeClient, s: State) {
        for _ in 0..200 {
            if client.state() == s {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("peer never reached {s:?} (was {:?})", client.state());
    }

    fn init_payload() -> Value {
        json!({"protocolVersion":6,"capabilities":{"ui":[],"timeoutMs":10000},"projectTrusted":true,"keybindings":{}})
    }

    /// The agent_task's bookkeeping subset: apply the peer registry events
    /// (ready/tools_changed/tools_activated/providers_changed) so the
    /// runtime sees them, without the full agent loop.
    fn drive(rt: Arc<BridgeRuntime>, mut events: mpsc::UnboundedReceiver<PeerEvent>) {
        tokio::spawn(async move {
            while let Some(w) = events.recv().await {
                match w.ev.get("type").and_then(Value::as_str) {
                    Some("ready") => rt.on_ready(w.peer, &w.ev),
                    Some("tools_changed") => rt.on_tools_changed(w.peer, &w.ev),
                    Some("tools_activated") => rt.on_tools_activated(w.peer, &w.ev),
                    Some("providers_changed") => rt.on_providers_changed(w.peer, &w.ev),
                    _ => {}
                }
            }
        });
    }

    async fn spawn_fake_peer(
        manifest: &std::path::Path,
        cwd: &std::path::Path,
        name: &str,
        tool: Option<&str>,
        extra: &[&str],
    ) -> (Arc<BridgeClient>, mpsc::UnboundedReceiver<Value>, String) {
        let script = manifest.join("tests/fixtures/fake-v6-peer.mjs");
        let mut args = vec!["--name".into(), name.to_string()];
        if let Some(t) = tool {
            args.push("--tool".into());
            args.push(t.to_string());
        }
        for a in extra {
            args.push(a.to_string());
        }
        let node = std::env::var("PI_RUST_NODE").unwrap_or_else(|_| "node".into());
        let mut program_args = vec![script.to_string_lossy().into_owned()];
        program_args.extend(args);
        let (child, tx, rx) = crate::transport::spawn_cmd(
            std::path::Path::new(&node),
            &program_args,
            cwd,
            Stdio::null(),
        )
        .await
        .unwrap_or_else(|e| panic!("spawning fake v6 peer {name}: {e}"));
        let (client, ev) = BridgeClient::connect(child, tx, rx);
        (Arc::new(client), ev, format!("peer-{name}"))
    }

    /// Init a peer (peer #0 excluded — the caller holds its ready receiver)
    /// and wait for its `ready`.
    async fn init_peer(rt: &BridgeRuntime, i: usize) -> Value {
        let resp = rt.peer_client(i).request_init("init", init_payload()).await;
        assert!(
            matches!(resp, Decision::Response(r) if r.get("success") == Some(&json!(true))),
            "peer {i} init failed"
        );
        let ready_rx = rt
            .take_peer_ready_rx(i)
            .unwrap_or_else(|| panic!("peer {i} ready receiver missing"));
        tokio::time::timeout(Duration::from_secs(15), ready_rx)
            .await
            .unwrap_or_else(|_| panic!("peer {i} ready timed out"))
            .unwrap_or_else(|_| panic!("peer {i} ready channel closed"))
    }

    /// The acceptance test: sidecar + two fake v6 peers, kill one mid-session.
    #[tokio::test]
    async fn n_peer_sidecar_plus_two_fake_peers_kill_one() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = std::env::temp_dir().join(format!("pi-rust-wp1207-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("agent")).unwrap();
        let node = std::env::var("PI_RUST_NODE").unwrap_or_else(|_| "node".into());
        let sidecar = manifest.join("sidecar/index.mjs");

        // Peer #0: the real sidecar, no extensions (no tools, protocol
        // defaults).
        let (child, tx, rx) = crate::transport::spawn(
            &node,
            &sidecar,
            &[
                "--agent-dir".into(),
                tmp.join("agent").to_string_lossy().into(),
            ],
            &tmp,
            Stdio::null(),
        )
        .await
        .expect("spawning sidecar");
        let (c0, ev0) = BridgeClient::connect(child, tx, rx);

        // Peers #1/#2: fake v6 peers (Rust extension subprocess stand-ins),
        // both touching the tool_call input so the thread is observable.
        let (c1, ev1, p1) =
            spawn_fake_peer(manifest, &tmp, "alpha", Some("alpha_tool"), &["--touch"]).await;
        let (c2, ev2, p2) =
            spawn_fake_peer(manifest, &tmp, "beta", Some("beta_tool"), &["--touch"]).await;

        let (rt, events, sidecar_ready_rx) = BridgeRuntime::new(
            Arc::new(c0),
            ev0,
            "sidecar".into(),
            vec![(c1.clone(), ev1, p1.clone()), (c2.clone(), ev2, p2.clone())],
        );
        let rt = Arc::new(rt);
        drive(rt.clone(), events);

        // Handshake: init + ready on all three peers.
        let sidecar_ready = tokio::join!(
            async {
                let resp = rt
                    .sidecar_client()
                    .request_init("init", init_payload())
                    .await;
                assert!(
                    matches!(resp, Decision::Response(r) if r.get("success") == Some(&json!(true))),
                    "sidecar init failed"
                );
                tokio::time::timeout(Duration::from_secs(15), sidecar_ready_rx)
                    .await
                    .expect("sidecar ready timed out")
                    .expect("sidecar ready channel closed")
            },
            async { init_peer(&rt, 1).await },
            async { init_peer(&rt, 2).await },
        )
        .0;
        assert_eq!(
            sidecar_ready.get("apiVersion").and_then(Value::as_u64),
            Some(0),
            "sidecar ready: {sidecar_ready}"
        );
        assert_eq!(rt.peer_client(0).state(), State::Running);
        assert_eq!(rt.peer_client(1).state(), State::Running);
        assert_eq!(rt.peer_client(2).state(), State::Running);

        // Tool merge: the two peers' tools (the sidecar has none).
        let tools0 = rt.model_tools();
        let names = tools0
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["alpha_tool", "beta_tool"],
            "model tools: {names:?}"
        );

        // Decision combination: the tool_call input threads through the
        // peers in architecture order (both touch it).
        let payload = json!({"event":{"type":"tool_call","toolCallId":"t1","toolName":"bash","input":{"command":"echo hi"}}});
        match rt.decision("tool_call", payload).await {
            Decision::Response(r) => {
                assert_eq!(r.get("success"), Some(&json!(true)), "tool_call: {r}");
                let data = &r["data"];
                assert_eq!(data.pointer("/input/alpha-touched"), Some(&json!(true)));
                assert_eq!(data.pointer("/input/beta-touched"), Some(&json!(true)));
                assert_eq!(data.pointer("/input/command"), Some(&json!("echo hi")));
            }
            Decision::Unavailable => panic!("tool_call unavailable with all peers running"),
        }

        // extension_tool_call routes to the OWNING peer.
        match rt
            .request(
                "extension_tool_call",
                json!({"toolCallId":"x1","toolName":"beta_tool","input":{}}),
            )
            .await
        {
            Decision::Response(r) => {
                assert_eq!(r.get("success"), Some(&json!(true)), "beta call: {r}");
                assert_eq!(
                    r.pointer("/data/content/0/text"),
                    Some(&json!("beta says hi"))
                );
            }
            Decision::Unavailable => panic!("beta tool call unavailable"),
        }

        // Kill alpha MID-SESSION (no respawn).
        rt.peer_client(1).child_kill().await.expect("killing alpha");
        wait_state(&rt.peer_client(1), State::Degraded).await;

        // Alpha's tools drop from the model set; beta's stay.
        let tools1 = rt.model_tools();
        let names = tools1
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["beta_tool"], "after kill: {names:?}");

        // Alpha's tool is no longer routable: the sidecar's exact typed error.
        match rt
            .request(
                "extension_tool_call",
                json!({"toolCallId":"x2","toolName":"alpha_tool","input":{}}),
            )
            .await
        {
            Decision::Response(r) => {
                assert_eq!(
                    r.get("success"),
                    Some(&json!(false)),
                    "alpha after kill: {r}"
                );
                assert_eq!(
                    r.get("error").and_then(Value::as_str),
                    Some("Unknown extension tool: alpha_tool")
                );
            }
            Decision::Unavailable => panic!("alpha tool call unavailable"),
        }

        // The surviving peer still serves decisions (the dead one is skipped).
        match rt
            .decision(
                "tool_call",
                json!({"event":{"type":"tool_call","toolCallId":"t2","toolName":"bash","input":{"command":"echo again"}}}),
            )
            .await
        {
            Decision::Response(r) => {
                let data = &r["data"];
                assert_eq!(data.pointer("/input/beta-touched"), Some(&json!(true)));
                assert!(
                    data.pointer("/input/alpha-touched").is_none(),
                    "dead peer must not answer: {r}"
                );
            }
            Decision::Unavailable => panic!("tool_call after kill: the surviving peer must answer"),
        }

        // Sidecar exit-code semantics preserved: clean shutdown, no failure.
        let fail: Mutex<Option<String>> = Mutex::new(None);
        rt.shutdown(&fail).await;
        assert!(
            fail.lock().unwrap().is_none(),
            "sidecar shutdown: {:?}",
            fail.lock().unwrap()
        );
        // The surviving peer got session_shutdown (or stdin EOF): Stopped.
        wait_state(&rt.peer_client(2), State::Stopped).await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// First `block` wins (later peers are not asked) + a tool NAME collision
    /// drops the later peer's tool (the architecture order decides).
    #[tokio::test]
    async fn first_block_wins_and_collision_drops_later() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = std::env::temp_dir().join(format!("pi-rust-wp1207b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // No sidecar here: the sidecar slot is the dead client (a spawn
        // failure is a legal state — the run continues with the peers).
        let (dead, ev) = BridgeClient::dead();
        let (c1, ev1, p1) =
            spawn_fake_peer(manifest, &tmp, "alpha", Some("shared"), &["--block"]).await;
        let (c2, ev2, p2) =
            spawn_fake_peer(manifest, &tmp, "beta", Some("shared"), &["--touch"]).await;
        let (rt, events, _sidecar_ready) = BridgeRuntime::new(
            Arc::new(dead),
            ev,
            "sidecar".into(),
            vec![(c1.clone(), ev1, p1), (c2.clone(), ev2, p2)],
        );
        let rt = Arc::new(rt);
        drive(rt.clone(), events);
        let _ = tokio::join!(async { init_peer(&rt, 1).await }, async {
            init_peer(&rt, 2).await
        });

        // First block wins: alpha blocks, so beta is never asked (its touch
        // must NOT be in the response).
        match rt
            .decision(
                "tool_call",
                json!({"event":{"type":"tool_call","toolCallId":"t1","toolName":"bash","input":{}}}),
            )
            .await
        {
            Decision::Response(r) => {
                assert_eq!(r.pointer("/data/result/block"), Some(&json!(true)), "block: {r}");
                assert_eq!(
                    r.pointer("/data/result/reason"),
                    Some(&json!("blocked by alpha"))
                );
                assert!(
                    r.pointer("/data/input/beta-touched").is_none(),
                    "the peer after a block must not be asked: {r}"
                );
            }
            Decision::Unavailable => panic!("tool_call unavailable"),
        }

        // Collision: both peers registered "shared" — the earlier peer
        // (path order) owns it, the later one's tool is dropped.
        let tools = rt.model_tools();
        assert_eq!(tools.len(), 1, "collision merge: {tools:?}");
        assert_eq!(tools[0].get("name").and_then(Value::as_str), Some("shared"));

        let fail: Mutex<Option<String>> = Mutex::new(None);
        rt.shutdown(&fail).await;
        assert!(
            fail.lock().unwrap().is_none(),
            "shutdown: {:?}",
            fail.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Completeness-gap fix 1 (sidecar exit-code edge): the sidecar (peer
    /// #0) exits non-zero MID-HANDSHAKE — after answering `init`, before
    /// `ready`, so it never reaches `Running`. The pre-WP-1207 (1:1 cli)
    /// semantics, pinned: the run continues with built-ins and the exit
    /// code is NEVER read (no `fail` recorded, no degraded flag) → the
    /// process exits 0, not 2. (A sidecar that reached `Running` still
    /// gets the exit-code check; a mid-run crash still exits 3 via
    /// `degraded_seen`.)
    #[tokio::test]
    async fn sidecar_dies_mid_handshake_exit_code_unchanged() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = std::env::temp_dir().join(format!("pi-rust-wp1207c-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let node = std::env::var("PI_RUST_NODE").unwrap_or_else(|_| "node".into());
        // The "sidecar" here is the fake v6 peer in the sidecar slot, dying
        // mid-handshake with exit code 7.
        let (child, tx, rx) = crate::transport::spawn_cmd(
            std::path::Path::new(&node),
            &[
                manifest
                    .join("tests/fixtures/fake-v6-peer.mjs")
                    .to_string_lossy()
                    .into_owned(),
                "--name".into(),
                "dying".into(),
                "--die-after-init".into(),
                "7".into(),
            ],
            &tmp,
            Stdio::null(),
        )
        .await
        .unwrap_or_else(|e| panic!("spawning dying sidecar: {e}"));
        let (c0, ev0) = BridgeClient::connect(child, tx, rx);
        let (rt, events, _sidecar_ready) =
            BridgeRuntime::new(Arc::new(c0), ev0, "sidecar".into(), Vec::new());
        let rt = Arc::new(rt);
        drive(rt.clone(), events);

        // Handshake: init is answered, then the sidecar exits 7 before
        // `ready` — it never reaches `Running`.
        let resp = rt
            .sidecar_client()
            .request_init("init", init_payload())
            .await;
        assert!(
            matches!(resp, Decision::Response(r) if r.get("success") == Some(&json!(true))),
            "dying sidecar init failed"
        );
        assert_eq!(
            rt.sidecar_client().wait_exited().await,
            Some(Some(7)),
            "dying sidecar must exit 7"
        );
        // Never reached `Running` (no `ready`) → Stopped, not Degraded.
        assert_eq!(rt.sidecar_client().state(), State::Stopped);
        assert!(
            !rt.sidecar_degraded_seen(),
            "a pre-Running death is not a mid-run degrade"
        );

        // THE PIN: the pre-Running exit code is NOT a run failure (the 1:1
        // client's exact gate: the exit code is only waited for and checked
        // when the bridge reached `Running`). Run outcome: no `fail`, no
        // degraded → the process exits 0.
        let fail: Mutex<Option<String>> = Mutex::new(None);
        rt.shutdown(&fail).await;
        assert!(
            fail.lock().unwrap().is_none(),
            "sidecar death mid-handshake must not record a failure: {:?}",
            fail.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Completeness-gap fix 2 (flags aggregation): `flags()` aggregates the
    /// peers' `ready.flags` in architecture order (sidecar slot → user
    /// peers in path order, each in its wire order); a flag-name collision:
    /// the EARLIER source wins, the later one is dropped (the
    /// tool-collision rule's direction). Declared types survive the wire.
    #[tokio::test]
    async fn flags_aggregated_architecture_order_collision_earlier_wins() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = std::env::temp_dir().join(format!("pi-rust-wp1207d-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Dead sidecar slot (spawn failure) + two flag-only peers, both
        // registering the flag name "shared" (alpha first in path order).
        let (dead, ev) = BridgeClient::dead();
        let (c1, ev1, p1) = spawn_fake_peer(
            manifest,
            &tmp,
            "alpha",
            None,
            &[
                "--flag",
                "shared:string:warn",
                "--flag",
                "alpha-only:boolean:true",
            ],
        )
        .await;
        let (c2, ev2, p2) = spawn_fake_peer(
            manifest,
            &tmp,
            "beta",
            None,
            &[
                "--flag",
                "shared:string:strict",
                "--flag",
                "beta-only:number:3",
            ],
        )
        .await;
        let (rt, events, _sidecar_ready) = BridgeRuntime::new(
            Arc::new(dead),
            ev,
            "sidecar".into(),
            vec![(c1.clone(), ev1, p1), (c2.clone(), ev2, p2)],
        );
        let rt = Arc::new(rt);
        drive(rt.clone(), events);
        let _ = tokio::join!(async { init_peer(&rt, 1).await }, async {
            init_peer(&rt, 2).await
        });

        let flags = rt.flags();
        let names: Vec<&str> = flags
            .iter()
            .filter_map(|f| f.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(
            names,
            vec!["shared", "alpha-only", "beta-only"],
            "architecture order, beta's duplicate dropped: {names:?}"
        );
        // Collision direction: alpha (the earlier source) wins `shared`.
        let shared = &flags[0];
        assert_eq!(
            shared.get("default"),
            Some(&json!("warn")),
            "earlier source wins: {shared}"
        );
        // Types survive the wire (the fixture coerces per declared type).
        assert_eq!(flags[1].get("default"), Some(&json!(true)));
        assert_eq!(flags[2].get("default"), Some(&json!(3)));
        assert_eq!(flags[2].get("extensionPath"), Some(&json!("beta")));

        let fail: Mutex<Option<String>> = Mutex::new(None);
        rt.shutdown(&fail).await;
        assert!(
            fail.lock().unwrap().is_none(),
            "shutdown: {:?}",
            fail.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Bug fix 1 (HIGH): a later peer's null / no-op answer must NOT erase
    /// an earlier peer's `input` transform (the old combine took the LAST
    /// answer). Architecture order here: alpha (transforms `hello` →
    /// `hello:A`) → null (no handlers: `data: null`) → noop (answers
    /// `continue`). The run must use alpha's transform — the combined
    /// result is `{ action: "transform", text: "hello:A" }`, exactly what
    /// the upstream `emitInput` combination produces.
    #[tokio::test]
    async fn input_transform_survives_later_null_and_noop() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = std::env::temp_dir().join(format!("pi-rust-wp1207in1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let (dead, ev) = BridgeClient::dead();
        let (c1, ev1, p1) = spawn_fake_peer(
            manifest,
            &tmp,
            "inalpha",
            None,
            &["--events", "input", "--transform-input", ":A"],
        )
        .await;
        let (c2, ev2, p2) =
            spawn_fake_peer(manifest, &tmp, "innull", None, &["--no-handlers"]).await;
        let (c3, ev3, p3) =
            spawn_fake_peer(manifest, &tmp, "innoop", None, &["--events", "input"]).await;
        let (rt, events, _sidecar_ready) = BridgeRuntime::new(
            Arc::new(dead),
            ev,
            "sidecar".into(),
            vec![(c1, ev1, p1), (c2, ev2, p2), (c3, ev3, p3)],
        );
        let rt = Arc::new(rt);
        drive(rt.clone(), events);
        let _ = tokio::join!(
            async { init_peer(&rt, 1).await },
            async { init_peer(&rt, 2).await },
            async { init_peer(&rt, 3).await },
        );

        // THE PIN: alpha's transform must survive the later null + no-op
        // answers (before the fix the combined data was the LAST answer —
        // the no-op `continue` — and the run used the original input).
        match rt
            .decision(
                "input",
                json!({"event":{"type":"input","text":"hello","source":"typed"}}),
            )
            .await
        {
            Decision::Response(r) => {
                assert_eq!(r.get("success"), Some(&json!(true)), "input: {r}");
                assert_eq!(
                    r.pointer("/data/action"),
                    Some(&json!("transform")),
                    "the earlier transform must survive the later null/no-op: {r}"
                );
                assert_eq!(
                    r.pointer("/data/text"),
                    Some(&json!("hello:A")),
                    "the run must use alpha's transform: {r}"
                );
            }
            Decision::Unavailable => panic!("input unavailable with running peers"),
        }

        let fail: Mutex<Option<String>> = Mutex::new(None);
        rt.shutdown(&fail).await;
        assert!(
            fail.lock().unwrap().is_none(),
            "shutdown: {:?}",
            fail.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Bug fix 1 (the `handled` variant): the `handled` marker must survive
    /// the multi-answer combine — a null-answering peer BEFORE a handled
    /// peer (and the first-handled-wins short-circuit keeps it the ONLY
    /// handled in the combined data).
    #[tokio::test]
    async fn input_handled_survives_later_null() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = std::env::temp_dir().join(format!("pi-rust-wp1207in2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let (dead, ev) = BridgeClient::dead();
        let (c1, ev1, p1) =
            spawn_fake_peer(manifest, &tmp, "innull", None, &["--no-handlers"]).await;
        let (c2, ev2, p2) = spawn_fake_peer(
            manifest,
            &tmp,
            "inhandled",
            None,
            &["--events", "input", "--handled-input"],
        )
        .await;
        let (rt, events, _sidecar_ready) = BridgeRuntime::new(
            Arc::new(dead),
            ev,
            "sidecar".into(),
            vec![(c1, ev1, p1), (c2, ev2, p2)],
        );
        let rt = Arc::new(rt);
        drive(rt.clone(), events);
        let _ = tokio::join!(async { init_peer(&rt, 1).await }, async {
            init_peer(&rt, 2).await
        });

        // THE PIN: the combined data (≥2 successful answers) is the handled
        // result — the run drops the input (no agent turn).
        match rt
            .decision(
                "input",
                json!({"event":{"type":"input","text":"hello","source":"typed"}}),
            )
            .await
        {
            Decision::Response(r) => {
                assert_eq!(r.get("success"), Some(&json!(true)), "input: {r}");
                assert_eq!(
                    r.pointer("/data/action"),
                    Some(&json!("handled")),
                    "handled must survive the combine: {r}"
                );
            }
            Decision::Unavailable => panic!("input unavailable with running peers"),
        }

        let fail: Mutex<Option<String>> = Mutex::new(None);
        rt.shutdown(&fail).await;
        assert!(
            fail.lock().unwrap().is_none(),
            "shutdown: {:?}",
            fail.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Bug fix 2: kill the sidecar mid-session, then shut down. No panic
    /// (the old `Ok(None) => unreachable!` / 10 s hang path) and the wait
    /// RESOLVES instead of hanging on a code-less exit. The run keeps the
    /// crashed-sidecar exit-code semantics, recorded per platform: unix
    /// kill = signal death (`status.code()` None) → exit 3 via
    /// `degraded_seen`, NOT a "did not exit" shutdown failure (exit 2);
    /// windows kill = non-zero exit (no signals) → the non-zero-shutdown-
    /// exit arm records the failure (the pre-existing rule).
    #[tokio::test]
    async fn sidecar_sigkill_mid_session_shutdown_no_panic() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = std::env::temp_dir().join(format!("pi-rust-wp1207kill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let node = std::env::var("PI_RUST_NODE").unwrap_or_else(|_| "node".into());

        // The fake v6 peer stands in for the sidecar (the kill + shutdown
        // semantics are transport-level, identical for both).
        let (child, tx, rx) = crate::transport::spawn_cmd(
            std::path::Path::new(&node),
            &[
                manifest
                    .join("tests/fixtures/fake-v6-peer.mjs")
                    .to_string_lossy()
                    .into_owned(),
                "--name".into(),
                "sigkillsidecar".into(),
            ],
            &tmp,
            Stdio::null(),
        )
        .await
        .unwrap_or_else(|e| panic!("spawning sidecar: {e}"));
        let (c0, ev0) = BridgeClient::connect(child, tx, rx);
        let (rt, events, sidecar_ready_rx) =
            BridgeRuntime::new(Arc::new(c0), ev0, "sidecar".into(), Vec::new());
        let rt = Arc::new(rt);
        drive(rt.clone(), events);
        let resp = rt
            .sidecar_client()
            .request_init("init", init_payload())
            .await;
        assert!(
            matches!(resp, Decision::Response(r) if r.get("success") == Some(&json!(true))),
            "sidecar init failed"
        );
        let ready = tokio::time::timeout(Duration::from_secs(15), sidecar_ready_rx)
            .await
            .expect("sidecar ready timed out")
            .expect("sidecar ready channel closed");
        assert_eq!(ready.get("apiVersion").and_then(Value::as_u64), Some(0));
        assert_eq!(rt.sidecar_client().state(), State::Running);

        // SIGKILL mid-session, then shut down IMMEDIATELY (the state may
        // still be Running when the shutdown's wait starts — the exact
        // window the old code got wrong: a code-less exit made
        // `wait_exited` hang the full 10 s and record a "did not exit"
        // failure).
        rt.sidecar_client()
            .child_kill()
            .await
            .expect("killing sidecar");
        let fail: Mutex<Option<String>> = Mutex::new(None);
        rt.shutdown(&fail).await; // must return promptly, no panic

        // THE PINS (cross-platform): the abrupt death is NOT treated as a
        // clean exit — it is recorded — and the wait RESOLVED instead of
        // hanging 10 s (the pre-fix symptom for a code-less exit).
        //   unix: a kill is a signal death (`status.code()` None) → the
        //         old 1:1 cli's crashed-sidecar rule (degraded → run exits
        //         3, no shutdown failure).
        //   windows: a kill is a non-zero exit (no signals) → the
        //         non-zero-shutdown-exit arm records a failure.
        let fail = fail.lock().unwrap().clone();
        assert!(
            rt.sidecar_degraded_seen() || fail.is_some(),
            "a killed sidecar must not be treated as a clean exit: degraded={} fail={fail:?}",
            rt.sidecar_degraded_seen()
        );
        assert!(
            fail.as_deref() != Some("sidecar did not exit after session_shutdown"),
            "the wait must resolve on a code-less exit, not hang 10 s: {fail:?}"
        );
        #[cfg(unix)]
        {
            // unix: kill = signal death → the old 1:1 cli's crashed-
            // sidecar rule (degraded → run exit 3), and no shutdown failure.
            assert!(
                rt.sidecar_degraded_seen(),
                "unix signal death is a degrade (run exit code 3)"
            );
            assert!(
                fail.is_none(),
                "a signal death is not a 'did not exit' shutdown failure: {fail:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Bug fix 3: a peer whose `ready` arrives AFTER the session started
    /// (late handshake) must get a `session_start` catch-up before it is
    /// activated — otherwise its handlers run half-initialized (no session
    /// context). The fixture's input handler is gated on having seen
    /// `session_start`, so a working transform mid-session is the proof.
    #[tokio::test]
    async fn late_ready_gets_session_start_catchup() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = std::env::temp_dir().join(format!("pi-rust-wp1207late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let (dead, ev) = BridgeClient::dead();
        let (c1, ev1, p1) = spawn_fake_peer(
            manifest,
            &tmp,
            "late",
            None,
            &[
                "--events",
                "session_start,input",
                "--ready-delay",
                "800",
                "--session-start-prefix",
                "late:",
            ],
        )
        .await;
        let (rt, events, _sidecar_ready) =
            BridgeRuntime::new(Arc::new(dead), ev, "sidecar".into(), vec![(c1, ev1, p1)]);
        let rt = Arc::new(rt);
        drive(rt.clone(), events);

        // Handshake started; `ready` is delayed 800 ms.
        let ready_rx = rt
            .take_peer_ready_rx(1)
            .unwrap_or_else(|| panic!("peer 1 ready receiver missing"));
        let resp = rt.peer_client(1).request_init("init", init_payload()).await;
        assert!(
            matches!(resp, Decision::Response(r) if r.get("success") == Some(&json!(true))),
            "peer init failed"
        );
        // The session starts BEFORE the peer's late `ready` arrives.
        rt.mark_session_started();
        let _ready = tokio::time::timeout(Duration::from_secs(15), ready_rx)
            .await
            .expect("late ready timed out")
            .expect("late ready channel closed");
        assert_eq!(rt.peer_client(1).state(), State::Running);

        // THE PIN: the catch-up reached the peer — its session-start-gated
        // input handler is active mid-session (without the catch-up it
        // answers `continue` and the transform never happens).
        match rt
            .decision(
                "input",
                json!({"event":{"type":"input","text":"hello","source":"typed"}}),
            )
            .await
        {
            Decision::Response(r) => {
                assert_eq!(r.get("success"), Some(&json!(true)), "input: {r}");
                assert_eq!(
                    r.pointer("/data/action"),
                    Some(&json!("transform")),
                    "the late peer's handler must have seen the session_start catch-up: {r}"
                );
                assert_eq!(
                    r.pointer("/data/text"),
                    Some(&json!("late:hello")),
                    "the run must use the late peer's transform: {r}"
                );
            }
            Decision::Unavailable => panic!("input unavailable with the late peer running"),
        }

        let fail: Mutex<Option<String>> = Mutex::new(None);
        rt.shutdown(&fail).await;
        assert!(
            fail.lock().unwrap().is_none(),
            "shutdown: {:?}",
            fail.lock().unwrap()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Bug fix 4: the per-peer DEGRADED diagnostic is TOTAL — every
    /// Running→Degraded transition produces exactly one line, from
    /// whichever call site observes it first:
    /// - alpha: killed (exit path) → observed by a tool-set read → exactly
    ///   one line, and a second observation does not re-log;
    /// - beta: killed (exit path) then marked Stopped by the shutdown
    ///   BEFORE any observation — the double transition that swallowed the
    ///   line before the fix (the gate keyed on the CURRENT state) → still
    ///   exactly one line;
    /// - the dead sidecar slot (never Running) → never a line.
    /// (The request-timeout (hang) path degrades through the same gate and
    /// is observed by `peer_decision`'s post-request call — forcing it
    /// needs the 30 s `INIT_TIMEOUT_MS`, which the suite does not pay.)
    #[tokio::test]
    async fn degraded_line_total_exactly_once_per_peer() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tmp = std::env::temp_dir().join(format!("pi-rust-wp1207deg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let _guard = CORELOG_LOCK.lock().await;
        let log_path = tmp.join("corelog.txt");
        crate::corelog::set_log_file(&log_path);

        let (dead, ev) = BridgeClient::dead();
        let (c1, ev1, p1) = spawn_fake_peer(manifest, &tmp, "degr-alpha", None, &[]).await;
        let (c2, ev2, p2) = spawn_fake_peer(manifest, &tmp, "degr-beta", None, &[]).await;
        let (rt, events, _sidecar_ready) = BridgeRuntime::new(
            Arc::new(dead),
            ev,
            "sidecar".into(),
            vec![(c1, ev1, p1), (c2, ev2, p2)],
        );
        let rt = Arc::new(rt);
        drive(rt.clone(), events);
        let _ = tokio::join!(async { init_peer(&rt, 1).await }, async {
            init_peer(&rt, 2).await
        });

        // Path 1 (exit): kill alpha; a tool-set read observes the degrade.
        rt.peer_client(1).child_kill().await.expect("killing alpha");
        wait_state(&rt.peer_client(1), State::Degraded).await;
        rt.model_tools();
        assert_eq!(
            count_peer_degraded_lines(&log_path, "peer-degr-alpha"),
            1,
            "the exit-path degrade must log exactly one line"
        );
        rt.model_tools(); // a second observation must not re-log
        assert_eq!(
            count_peer_degraded_lines(&log_path, "peer-degr-alpha"),
            1,
            "no second DEGRADED line"
        );

        // Path 2 (the swallowed double transition): kill beta, then mark it
        // Stopped (the shutdown does this) BEFORE any observation.
        rt.peer_client(2).child_kill().await.expect("killing beta");
        wait_state(&rt.peer_client(2), State::Degraded).await;
        rt.peer_client(2).set_stopped();
        rt.model_tools();
        assert_eq!(
            count_peer_degraded_lines(&log_path, "peer-degr-beta"),
            1,
            "a Stopped after the degrade must not swallow the line"
        );

        // Never-Running (dead slot, pre-Running): no per-peer line.
        assert_eq!(
            count_peer_degraded_lines(&log_path, "sidecar"),
            0,
            "a peer that never reached Running never logs DEGRADED"
        );

        crate::corelog::reset();
        drop(_guard);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
