//! E5S16 (ADR 0007 / D22): the core-native llama.cpp provider — the port of
//! the upstream `llama` extension's provider side (`client.ts`,
//! `huggingface.ts`, `provider.ts`): GGUF model resolution against a local
//! llama.cpp router's catalog, the HuggingFace download path (progress +
//! cache semantics per upstream), and the streaming wire itself.
//!
//! Contract (upstream — there is NO server spawn anywhere upstream): the
//! llama.cpp server is user-provided/already-running; the core only talks to
//! it. Server URL: the stored `llama` credential's `env.LLAMA_BASE_URL`,
//! then the `LLAMA_BASE_URL` env var, then `http://127.0.0.1:9931`. The
//! wire is OpenAI chat/completions (`{server}/v1`) — the driver is the
//! built-in [`OpenAiDriver`](super::OpenAiDriver) (upstream provider.ts maps
//! llama models to `api: "openai-completions"`), so no new wire code exists.
//! Pure HTTP (reqwest/rustls) → cross-platform by construction (no spawn,
//! nothing platform-specific); an unreachable server is a typed error.
//!
//! Skipped vs upstream (noted on the epics line): classifier/decision
//! models (System One routing), the chat-template thinking map, the `/llama`
//! TUI manager (ui.ts) — a download/load progress status line stands in.
use super::{block_on_worker, OpenAiDriver, ProviderDriver};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:9931";
/// Upstream: every request carries a 15 s timeout (`AbortSignal.timeout(15_000)`).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Upstream poll cadences (client.ts loadAndWait 250 ms, downloadAndWait 500 ms).
#[allow(dead_code)] // LOAD_POLL: the /llama UI slice (scoped out) — loadAndWait
const LOAD_POLL: Duration = Duration::from_millis(250);
const DOWNLOAD_POLL: Duration = Duration::from_millis(500);
/// Overall deadline for the download wait: a router that accepts POST
/// `/models` but never surfaces the model would otherwise poll forever (the
/// CLI hangs with no escape). 30 min bounds slow multi-GB downloads.
// shortcut: one overall deadline, not an idle-since-last-progress one — a
// legitimate >30 min download on a very slow link is cut; upgrade to an
// idle timeout if that bites.
const DOWNLOAD_WAIT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

// ---------------------------------------------------------------------------
// URL + formatting helpers (client.ts)
// ---------------------------------------------------------------------------

/// Upstream `normalizeLlamaServerUrl`: trim, http/https only, drop
/// hash/search, strip trailing slashes and a trailing `/v1`, no trailing `/`.
pub fn normalize_server_url(value: &str) -> Result<String> {
    let mut url = reqwest::Url::parse(value.trim())
        .with_context(|| format!("invalid llama.cpp server URL {value:?}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        bail!("Server URL must use http or https");
    }
    url.set_fragment(None);
    url.set_query(None);
    let path = url.path().trim_end_matches('/').to_string();
    let path = path.strip_suffix("/v1").unwrap_or(&path).to_string();
    let path = if path.is_empty() { "/".into() } else { path };
    url.set_path(&path);
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Upstream `llamaInferenceUrl`: the OpenAI wire base (`{server}/v1`).
pub fn llama_inference_url(server_url: &str) -> Result<String> {
    Ok(format!("{}/v1", normalize_server_url(server_url)?))
}

/// Upstream `formatBytes` (KiB/MiB/GiB/TiB; ≥10 → 1 decimal, else 2).
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let units = ["KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64 / 1024.0;
    let mut unit = units[0];
    let mut index = 1;
    while index < units.len() && value >= 1024.0 {
        value /= 1024.0;
        unit = units[index];
        index += 1;
    }
    if value >= 10.0 {
        format!("{value:.1} {unit}")
    } else {
        format!("{value:.2} {unit}")
    }
}

/// The one-line progress rendering used for the status line (the minimal
/// stand-in for the upstream `runWithProgress` UI): message, byte detail and
/// percent, e.g. `Downloading model — 1.2 GiB / 4.0 GiB (30%)`.
pub fn progress_line(p: &LlamaProgress) -> String {
    let mut line = p.message.clone();
    if let Some(detail) = &p.detail {
        line.push_str(&format!(" — {detail}"));
    }
    if let Some(ratio) = p.ratio {
        line.push_str(&format!(
            " ({}%)",
            (ratio.clamp(0.0, 1.0) * 100.0).round() as u64
        ));
    }
    line
}

// ---------------------------------------------------------------------------
// Router catalog types (client.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LlamaModelStatus {
    pub value: String,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub failed: Option<bool>,
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub progress: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LlamaArchitecture {
    #[serde(default)]
    pub input_modalities: Option<Vec<String>>,
    #[serde(default)]
    pub output_modalities: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LlamaModelInfo {
    pub id: String,
    pub status: LlamaModelStatus,
    /// `preset` models are the router's registered presets (the
    /// autoload-routable ones — provider.ts `modelIsSelectable`).
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub architecture: Option<LlamaArchitecture>,
}

/// Upstream `LlamaProgress` (the event shape the UI consumed): a message,
/// an optional 0..1 ratio and an optional byte detail.
#[derive(Debug, Clone, PartialEq)]
pub struct LlamaProgress {
    pub message: String,
    pub ratio: Option<f64>,
    pub detail: Option<String>,
}

/// Upstream `LlamaModelEvent` (`GET /models/sse` frames).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LlamaModelEvent {
    pub model: String,
    pub event: String,
    #[serde(default)]
    pub data: Option<Value>,
}

/// Upstream `parseLoadProgress`: `progress.{current|stage}` + the stage list
/// + the stage ratio → `Loading <stage>` with the position-in-stages ratio.
pub fn parse_load_progress(data: &Value) -> Option<LlamaProgress> {
    let progress = data.get("progress")?;
    let value = progress
        .get("current")
        .and_then(Value::as_str)
        .or_else(|| progress.get("stage").and_then(Value::as_str))?;
    let stages: Vec<&str> = progress
        .get("stages")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let stage_ratio = progress
        .get("value")
        .and_then(Value::as_f64)
        .map(|v| v.clamp(0.0, 1.0));
    let mut ratio = stage_ratio;
    if !stages.is_empty() {
        if let Some(index) = stages.iter().position(|s| *s == value) {
            ratio = Some((index as f64 + stage_ratio.unwrap_or(0.0)) / stages.len() as f64);
        }
    }
    Some(LlamaProgress {
        message: format!("Loading {}", value.replace('_', " ")),
        ratio,
        detail: None,
    })
}

/// Upstream `parseDownloadProgress`: sums `{done,total}` over the file
/// entries (nested under `progress` when present) → ratio + byte detail.
pub fn parse_download_progress(data: &Value) -> Option<LlamaProgress> {
    let files = data
        .get("progress")
        .filter(|p| p.is_object())
        .unwrap_or(data);
    let mut done: u64 = 0;
    let mut total: u64 = 0;
    if let Some(entries) = files.as_object() {
        for value in entries.values() {
            let (Some(d), Some(t)) = (
                value.get("done").and_then(Value::as_u64),
                value.get("total").and_then(Value::as_u64),
            ) else {
                continue;
            };
            // Server-trust boundary: an adversarial payload must not
            // overflow-panic (debug) or wrap to a garbage ratio (release).
            done = done.saturating_add(d);
            total = total.saturating_add(t);
        }
    }
    if total == 0 {
        return None;
    }
    Some(LlamaProgress {
        message: "Downloading model".into(),
        ratio: Some(done as f64 / total as f64),
        detail: Some(format!("{} / {}", format_bytes(done), format_bytes(total))),
    })
}

/// Upstream `modelIsSelectable` (provider.ts): loaded/sleeping always; an
/// unloaded preset only when the router autoloads on first use.
pub fn model_is_selectable(model: &LlamaModelInfo, router_autoload: bool) -> bool {
    match model.status.value.as_str() {
        "loaded" | "sleeping" => true,
        "unloaded" => {
            router_autoload
                && model.status.failed != Some(true)
                && model.source.as_deref() == Some("preset")
        }
        _ => false,
    }
}

/// Upstream `routerAutoloadEnabled`: only worth asking when unloaded presets
/// exist; a props failure means "no autoload" (best-effort, as upstream).
async fn router_autoload_enabled(client: &LlamaClient, catalog: &[LlamaModelInfo]) -> bool {
    let has_presets = catalog
        .iter()
        .any(|m| m.status.value == "unloaded" && m.source.as_deref() == Some("preset"));
    if !has_presets {
        return false;
    }
    matches!(client.props(None).await, Ok(v) if v.get("models_autoload") == Some(&json!(true)))
}

// ---------------------------------------------------------------------------
// SSE frame parsing (client.ts `watch`)
// ---------------------------------------------------------------------------

/// Splits a growing buffer on `\n\n` frame boundaries and extracts the
/// `data:` payload of each frame (CRLF already normalized by the caller).
/// Returns the payloads and leaves the unconsumed tail in `buffer`.
fn parse_sse_frames(buffer: &mut String) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(boundary) = buffer.find("\n\n") {
        let frame: String = buffer.drain(..boundary + 2).collect();
        let data: Vec<&str> = frame
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|l| l.trim_start())
            .collect();
        if !data.is_empty() {
            out.push(data.join("\n"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// The router client (client.ts `LlamaClient`)
// ---------------------------------------------------------------------------

pub struct LlamaClient {
    server_url: String,
    api_key: Option<String>,
    client: reqwest::Client,
}

impl LlamaClient {
    pub fn new(server_url: &str, api_key: Option<String>) -> Result<Self> {
        Ok(Self {
            server_url: normalize_server_url(server_url)?,
            api_key,
            client: reqwest::Client::new(),
        })
    }

    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    /// Upstream `fetchServer`: a connection failure names the server and the
    /// network-level cause (`Could not reach llama.cpp server at …`).
    fn send(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut req = req.timeout(REQUEST_TIMEOUT);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        req
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let url = format!("{}{path}", self.server_url);
        let mut builder = self.client.request(method, &url);
        if let Some(body) = body {
            builder = builder.json(&body);
        }
        let resp = self
            .send(builder)
            .send()
            .await
            .map_err(|e| connection_error(&self.server_url, &e))?;
        let status = resp.status();
        let payload: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!(payload_error(
                &payload,
                &format!("llama.cpp returned HTTP {}", status.as_u16())
            ));
        }
        Ok(payload)
    }

    /// Upstream `list`: validates the catalog shape — a payload without
    /// `data[]` entries carrying `id` + `status.value` is not a router.
    pub async fn list(&self) -> Result<Vec<LlamaModelInfo>> {
        let payload = self.request(reqwest::Method::GET, "/models", None).await?;
        let Some(data) = payload.get("data").and_then(Value::as_array) else {
            bail!("llama.cpp returned an invalid model catalog");
        };
        let mut models: Vec<LlamaModelInfo> = Vec::with_capacity(data.len());
        for entry in data {
            let ok = entry.get("id").and_then(Value::as_str).is_some()
                && entry
                    .pointer("/status/value")
                    .and_then(Value::as_str)
                    .is_some();
            if !ok {
                bail!("Server is not running in llama.cpp router mode");
            }
            models.push(
                serde_json::from_value(entry.clone()).context("invalid model catalog entry")?,
            );
        }
        Ok(models)
    }

    /// Upstream `list` with the reload flag (the post-download refresh).
    async fn list_reloaded(&self) -> Result<Vec<LlamaModelInfo>> {
        let payload = self
            .request(reqwest::Method::GET, "/models?reload=1", None)
            .await?;
        let Some(data) = payload.get("data").and_then(Value::as_array) else {
            bail!("llama.cpp returned an invalid model catalog");
        };
        let mut models: Vec<LlamaModelInfo> = Vec::with_capacity(data.len());
        for entry in data {
            models.push(
                serde_json::from_value(entry.clone()).context("invalid model catalog entry")?,
            );
        }
        Ok(models)
    }

    /// Upstream `props` (no model → server props; `models_autoload` decides
    /// whether unloaded presets are routable).
    pub async fn props(&self, model: Option<&str>) -> Result<Value> {
        let path = match model {
            Some(m) => format!("/props?model={}&autoload=false", urlencode(m)),
            None => "/props".into(),
        };
        let payload = self.request(reqwest::Method::GET, &path, None).await?;
        Ok(if payload.is_object() {
            payload
        } else {
            json!({})
        })
    }

    async fn post_model(&self, path: &str, model: &str) -> Result<()> {
        self.request(reqwest::Method::POST, path, Some(json!({"model": model})))
            .await?;
        Ok(())
    }

    /// Upstream `load` (the load flow's first step; the `unload`/cancel
    /// half of client.ts belongs to the /llama UI slice — scoped out, see
    /// the module doc).
    #[allow(dead_code)] // the /llama UI slice (scoped out) uses the load flow
    pub async fn load(&self, model: &str) -> Result<()> {
        self.post_model("/models/load", model).await
    }

    /// Upstream `download`: asks the router to fetch the GGUF (HuggingFace
    /// resolution + the server's own cache happen server-side — the client
    /// contract is the request + the wait).
    pub async fn download(&self, model: &str) -> Result<()> {
        self.post_model("/models", model).await
    }

    /// Upstream `watch`: reads the `/models/sse` event stream and forwards
    /// every well-formed `{model,event,data}` frame to `tx` until the stream
    /// ends (malformed frames are ignored — catalog polling stays
    /// authoritative, as upstream).
    async fn watch(&self, tx: tokio::sync::mpsc::UnboundedSender<LlamaModelEvent>) -> Result<()> {
        let resp = self.watch_request().send().await?;
        if !resp.status().is_success() {
            bail!("llama.cpp SSE returned HTTP {}", resp.status().as_u16());
        }
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("llama.cpp SSE stream error")?;
            buf.push_str(&String::from_utf8_lossy(&chunk).replace("\r\n", "\n"));
            for payload in parse_sse_frames(&mut buf) {
                if let Ok(event) = serde_json::from_str::<LlamaModelEvent>(&payload) {
                    if tx.send(event).is_err() {
                        break; // the waiter is gone
                    }
                }
            }
        }
        Ok(())
    }

    /// The SSE watch request — deliberately WITHOUT [`REQUEST_TIMEOUT`]:
    /// reqwest's timeout covers the WHOLE response, so the 15 s request
    /// timeout would kill the watcher 15 s into any real (multi-GB)
    /// download; the stream lives as long as the download (upstream watches
    /// for the full download). The waiter aborts the watcher task when the
    /// download ends. Auth still applies (as [`send`] does).
    fn watch_request(&self) -> reqwest::RequestBuilder {
        let mut req = self.client.get(format!("{}/models/sse", self.server_url));
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        req
    }

    /// Upstream `loadAndWait`: start the SSE watcher (progress), POST
    /// `/models/load`, poll the catalog until the entry is `loaded` (or a
    /// failure event/flag surfaces it).
    // shortcut: same unbounded poll shape as the pre-fix download wait (no
    // overall deadline) — dead code until the /llama UI slice lands; bound
    // it like download_and_wait then (bug round 1 #3 noted it).
    #[allow(dead_code)] // the /llama UI slice (scoped out) uses the load flow
    pub async fn load_and_wait(
        &self,
        model: &str,
        mut on_progress: impl FnMut(LlamaProgress),
    ) -> Result<LlamaModelInfo> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = tokio::spawn({
            let client = self.clone_for_watch();
            async move {
                let _ = client.watch(tx).await;
            }
        });
        let mut event_loaded = false;
        let mut event_error: Option<String> = None;
        let result = async {
            self.load(model).await?;
            on_progress(LlamaProgress {
                message: "Loading model".into(),
                ratio: None,
                detail: None,
            });
            loop {
                while let Ok(event) = rx.try_recv() {
                    if event.model != model {
                        continue;
                    }
                    if event.event != "model_status" && event.event != "status_change" {
                        continue;
                    }
                    if let Some(status) = event
                        .data
                        .as_ref()
                        .and_then(|d| d.pointer("/status"))
                        .and_then(Value::as_str)
                    {
                        if status == "loaded" {
                            event_loaded = true;
                        }
                        if status == "unloaded" {
                            event_error = Some("Model failed to load".into());
                        }
                    }
                    if let Some(p) = event.data.as_ref().and_then(parse_load_progress) {
                        on_progress(p);
                    }
                }
                let entry = self.list().await?.into_iter().find(|m| m.id == model);
                if let Some(entry) = &entry {
                    if entry.status.value == "loaded" {
                        return Ok(entry.clone());
                    }
                    if entry.status.failed == Some(true) || event_error.is_some() {
                        bail!(load_failure(Some(entry), event_error.as_deref()));
                    }
                } else if event_loaded {
                    // The event said loaded and the entry vanished — the
                    // upstream synthetic fallback.
                    return Ok(LlamaModelInfo {
                        id: model.into(),
                        status: LlamaModelStatus {
                            value: "loaded".into(),
                            args: None,
                            failed: None,
                            exit_code: None,
                            progress: None,
                        },
                        source: None,
                        architecture: None,
                    });
                }
                tokio::time::sleep(LOAD_POLL).await;
            }
        }
        .await;
        watcher.abort();
        result
    }

    /// Upstream `downloadAndWait`: watcher + POST `/models`, poll until the
    /// download finishes (event or catalog state), then return the RELOADED
    /// catalog (the upstream contract — the caller syncs from it). Bounded by
    /// [`DOWNLOAD_WAIT_TIMEOUT`]: a router that never surfaces the model is
    /// a typed error, not an infinite hang.
    pub async fn download_and_wait(
        &self,
        model: &str,
        on_progress: impl FnMut(LlamaProgress),
    ) -> Result<Vec<LlamaModelInfo>> {
        self.download_and_wait_within(model, DOWNLOAD_WAIT_TIMEOUT, on_progress)
            .await
    }

    /// The wait behind [`download_and_wait`] — the deadline is a parameter so
    /// the test exercises the bounded path with a short cap instead of the
    /// production 30 min.
    async fn download_and_wait_within(
        &self,
        model: &str,
        wait: Duration,
        mut on_progress: impl FnMut(LlamaProgress),
    ) -> Result<Vec<LlamaModelInfo>> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watcher = tokio::spawn({
            let client = self.clone_for_watch();
            async move {
                let _ = client.watch(tx).await;
            }
        });
        let mut finished = false;
        let mut failure: Option<String> = None;
        let mut saw_downloading = false;
        let mut polls: u32 = 0;
        let result = match tokio::time::timeout(wait, async {
            self.download(model).await?;
            on_progress(LlamaProgress {
                message: "Downloading model".into(),
                ratio: None,
                detail: None,
            });
            loop {
                while let Ok(event) = rx.try_recv() {
                    if event.model != model {
                        continue;
                    }
                    match event.event.as_str() {
                        "download_finished" => finished = true,
                        "download_failed" => {
                            failure = Some(payload_error(
                                event.data.as_ref().unwrap_or(&Value::Null),
                                "Download failed",
                            ));
                        }
                        "download_progress" => {
                            saw_downloading = true;
                            if let Some(p) = event.data.as_ref().and_then(parse_download_progress) {
                                on_progress(p);
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(f) = failure {
                    bail!(f);
                }
                let models = self.list().await?;
                polls += 1;
                let entry = models.iter().find(|m| m.id == model);
                if entry.map(|m| m.status.value == "downloading") == Some(true) {
                    saw_downloading = true;
                    if let Some(p) = entry
                        .and_then(|m| m.status.progress.as_ref())
                        .and_then(parse_download_progress)
                    {
                        on_progress(p);
                    }
                } else if finished || (entry.is_some() && (saw_downloading || polls >= 2)) {
                    return self.list_reloaded().await;
                }
                tokio::time::sleep(DOWNLOAD_POLL).await;
            }
        })
        .await
        {
            Ok(r) => r,
            // Not a `bail!` — the watcher must still be aborted below.
            Err(_) => Err(anyhow::anyhow!(
                "download of {model} did not progress — the router did not finish it within {} s",
                wait.as_secs()
            )),
        };
        watcher.abort();
        result
    }

    /// A cheap clone for the watcher task (the client is just URL + key +
    /// pool; reqwest::Client is itself an Arc).
    fn clone_for_watch(&self) -> LlamaClient {
        LlamaClient {
            server_url: self.server_url.clone(),
            api_key: self.api_key.clone(),
            client: self.client.clone(),
        }
    }
}

fn load_failure(entry: Option<&LlamaModelInfo>, event_error: Option<&str>) -> String {
    match entry.and_then(|m| m.status.exit_code) {
        Some(code) => format!("Model exited with code {code}"),
        None => event_error.unwrap_or("Model failed to load").to_string(),
    }
}

/// Upstream `connectionErrorDetail` + `fetchServer` message: the connection
/// failure names the server (the reqwest error chain is flattened).
fn connection_error(server_url: &str, err: &reqwest::Error) -> anyhow::Error {
    let mut detail = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(s) = source {
        if !s.to_string().is_empty() {
            detail = s.to_string();
        }
        source = s.source();
    }
    anyhow::anyhow!("Could not reach llama.cpp server at {server_url}: {detail}")
}

/// Upstream `errorMessage`: `payload.error.message` when present, else the
/// fallback (the router's error shape is `{error:{message}}`).
fn payload_error(payload: &Value, fallback: &str) -> String {
    payload
        .pointer("/error/message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn urlencode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// HuggingFace client (huggingface.ts)
// ---------------------------------------------------------------------------

const DEFAULT_HF_URL: &str = "https://huggingface.co";
/// The e2e/test seam (the `*_BASE_URL` precedent — KIMI_BASE_URL etc.):
/// points the HF client at a mock; unset → huggingface.co.
const HF_BASE_URL_ENV: &str = "LLAMA_HF_BASE_URL";

#[derive(Debug, Clone, PartialEq)]
pub struct HfQuantization {
    pub name: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HfModelDetails {
    pub id: String,
    /// `false` | `"auto"` | `"manual"` (upstream `gated`).
    pub gated: Gated,
    pub quantizations: Vec<HfQuantization>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Gated {
    None,
    Auto,
    Manual,
}

/// Upstream `findHuggingFaceToken`: `HF_TOKEN`, then the token files
/// (`HF_TOKEN_PATH`, `HF_HOME/token`, `XDG_CACHE_HOME/huggingface/token`,
/// `~/.cache/huggingface/token`).
pub fn find_hugging_face_token() -> Option<String> {
    if let Ok(v) = std::env::var("HF_TOKEN") {
        let t = v.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("HF_TOKEN_PATH") {
        paths.push(std::path::PathBuf::from(p));
    }
    if let Ok(hf_home) = std::env::var("HF_HOME") {
        paths.push(std::path::Path::new(&hf_home).join("token"));
    }
    if let Ok(cache) = std::env::var("XDG_CACHE_HOME") {
        paths.push(
            std::path::Path::new(&cache)
                .join("huggingface")
                .join("token"),
        );
    }
    if let Some(home) = home_dir() {
        paths.push(home.join(".cache").join("huggingface").join("token"));
    }
    for path in paths {
        if let Ok(token) = std::fs::read_to_string(&path) {
            let t = token.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn home_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(std::path::PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(std::path::PathBuf::from)
    }
}

pub struct HfClient {
    token: Option<String>,
    base_url: String,
    client: reqwest::Client,
}

impl HfClient {
    pub fn new(token: Option<String>) -> Self {
        let base = std::env::var(HF_BASE_URL_ENV)
            .ok()
            .filter(|b| !b.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_HF_URL.into());
        Self {
            token,
            base_url: base.trim_end_matches('/').to_string(),
            client: reqwest::Client::new(),
        }
    }

    #[cfg(test)]
    pub fn with_base_url(token: Option<String>, base_url: &str) -> Self {
        Self {
            token,
            base_url: base_url.trim_end_matches('/').to_string(),
            client: reqwest::Client::new(),
        }
    }

    async fn request(
        &self,
        path: &str,
    ) -> Result<(
        reqwest::StatusCode,
        Option<Value>,
        reqwest::header::HeaderMap,
    )> {
        let url = format!("{}{path}", self.base_url);
        let mut builder = self.client.get(&url).timeout(REQUEST_TIMEOUT);
        if let Some(token) = &self.token {
            builder = builder.bearer_auth(token);
        }
        let resp = builder
            .send()
            .await
            .context("Hugging Face request failed")?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let payload: Value = resp.json().await.unwrap_or(Value::Null);
        Ok((status, Some(payload), headers))
    }

    /// Upstream `search`: GGUF-filtered, download-sorted, limit 20.
    #[allow(dead_code)] // the /llama UI slice (scoped out) uses the search flow
    pub async fn search(&self, query: &str) -> Result<Vec<(String, u64)>> {
        let path = format!(
            "/api/models?search={}&filter=gguf&sort=downloads&direction=-1&limit=20",
            urlencode(query)
        );
        let (status, payload, _) = self.request(&path).await?;
        let payload = payload.ok_or_else(|| anyhow::anyhow!("Hugging Face returned no body"))?;
        if !status.is_success() {
            bail!(hf_error(&payload, status));
        }
        let Some(list) = payload.as_array() else {
            bail!("Hugging Face returned invalid search results");
        };
        Ok(list
            .iter()
            .filter_map(|v| {
                Some((
                    v.get("id")?.as_str()?.to_string(),
                    v.get("downloads").and_then(Value::as_u64).unwrap_or(0),
                ))
            })
            .collect())
    }

    /// Upstream `details`: gated flag + the GGUF quantizations parsed from
    /// the file siblings (shard suffixes folded, `mmproj` skipped, sizes
    /// summed per quantization; Q4_K_M first, then smallest, then name).
    pub async fn details(&self, id: &str) -> Result<HfModelDetails> {
        let encoded: Vec<String> = id.split('/').map(urlencode).collect();
        let path = format!("/api/models/{}?blobs=true", encoded.join("/"));
        let (status, payload, headers) = self.request(&path).await?;
        let payload = payload.ok_or_else(|| anyhow::anyhow!("Hugging Face returned no body"))?;
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let delay = numeric_header(&headers, "retry-after").or_else(|| {
                headers
                    .get("ratelimit")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_rate_limit_delay)
            });
            bail!(delay.map_or_else(
                || "Hugging Face rate limit reached".to_string(),
                |d| format!("Hugging Face rate limit reached; retry in {d}s")
            ));
        }
        if !status.is_success() {
            bail!(hf_error(&payload, status));
        }
        let gated = match payload.get("gated").and_then(Value::as_str) {
            Some("auto") => Gated::Auto,
            Some("manual") => Gated::Manual,
            _ => Gated::None,
        };
        let mut sizes: Vec<(String, u64, bool)> = Vec::new(); // (name, total, complete)
        if let Some(siblings) = payload.get("siblings").and_then(Value::as_array) {
            for file in siblings {
                let Some(rfilename) = file.get("rfilename").and_then(Value::as_str) else {
                    continue;
                };
                if !rfilename.to_lowercase().ends_with(".gguf") {
                    continue;
                }
                let filename = rfilename.rsplit('/').next().unwrap_or(rfilename);
                if filename.to_lowercase().starts_with("mmproj") {
                    continue;
                }
                let stem = filename.strip_suffix(".gguf").unwrap_or(filename);
                let stem = strip_shard_suffix(stem);
                let Some(quantization) = quantization_of(stem) else {
                    continue;
                };
                let size = file.get("size").and_then(Value::as_u64);
                match sizes.iter_mut().find(|(n, _, _)| *n == quantization) {
                    Some(entry) => {
                        if let Some(s) = size {
                            // Server-trust boundary (same shape as
                            // parse_download_progress): shard sizes are
                            // server-controlled — an adversarial payload must
                            // not overflow-panic (debug) or wrap (release).
                            entry.1 = entry.1.saturating_add(s);
                        } else {
                            entry.2 = false;
                        }
                    }
                    None => sizes.push((quantization, size.unwrap_or(0), size.is_some())),
                }
            }
        }
        // Upstream sort: Q4_K_M first; then size ascending (unknown sizes
        // last); then name.
        sizes.sort_by(|a, b| {
            if a.0 == "Q4_K_M" && b.0 != "Q4_K_M" {
                return std::cmp::Ordering::Less;
            }
            if b.0 == "Q4_K_M" && a.0 != "Q4_K_M" {
                return std::cmp::Ordering::Greater;
            }
            let size_key = |e: &(String, u64, bool)| -> u64 {
                if e.2 {
                    e.1
                } else {
                    u64::MAX
                }
            };
            size_key(a).cmp(&size_key(b)).then_with(|| a.0.cmp(&b.0))
        });
        Ok(HfModelDetails {
            id: payload
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_string(),
            gated,
            quantizations: sizes
                .into_iter()
                .map(|(name, size, complete)| HfQuantization {
                    name,
                    size: if complete { Some(size) } else { None },
                })
                .collect(),
        })
    }
}

fn hf_error(payload: &Value, status: reqwest::StatusCode) -> String {
    let fallback = format!("Hugging Face returned HTTP {}", status.as_u16());
    payload
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&fallback)
        .to_string()
}

fn numeric_header(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// Upstream `parseRateLimitDelay`: the `t=<seconds>` field of a
/// `Retry-After`-style header value.
fn parse_rate_limit_delay(value: &str) -> Option<u64> {
    value
        .split(';')
        .filter_map(|part| part.strip_prefix("t="))
        .next()
        .and_then(|v| v.trim().parse().ok())
}

/// Upstream `SHARD_SUFFIX_PATTERN` (`-\d{5}-of-\d{5}$` — 15 chars).
fn strip_shard_suffix(stem: &str) -> &str {
    // -NNNNN-of-NNNNN
    const LEN: usize = 15;
    if stem.len() < LEN {
        return stem;
    }
    // The offset slice can land inside a multi-byte char (unicode HF
    // filenames) — keep the stem unchanged instead of panicking. A matching
    // ASCII tail starts with `-`, which is always a char boundary, so the
    // guard loses no real strip.
    if !stem.is_char_boundary(stem.len() - LEN) {
        return stem;
    }
    let tail = &stem[stem.len() - LEN..];
    let b = tail.as_bytes();
    // -NNNNN-of-NNNNN
    let ok = b[0] == b'-'
        && b[1..6].iter().all(u8::is_ascii_digit)
        && &b[6..9] == b"-of"
        && b[9] == b'-'
        && b[10..15].iter().all(u8::is_ascii_digit);
    if ok {
        &stem[..stem.len() - LEN]
    } else {
        stem
    }
}

/// The hand-written port of upstream `QUANTIZATION_PATTERN`
/// (`(?:^|[-_.])((?:UD-)?(?:IQ\d(?:_[A-Z0-9]+)+|Q\d(?:_[A-Z0-9]+)+|BF16|F16|F32|MXFP\d(?:_[A-Z0-9]+)*))$`,
/// case-insensitive): the LEFTMOST position where the grammar matches the
/// remainder to the end wins (the regex's leftmost-match semantics). The
/// workspace has no regex dependency and gains none.
pub fn quantization_of(stem: &str) -> Option<String> {
    let bytes = stem.as_bytes();
    for start in 0..=bytes.len() {
        if start > 0 && !matches!(bytes[start - 1], b'-' | b'_' | b'.') {
            continue;
        }
        if matches_quantization(&stem[start..]) {
            return Some(stem[start..].to_ascii_uppercase());
        }
    }
    None
}

fn matches_quantization(rest: &str) -> bool {
    let b = rest.as_bytes();
    let mut i = 0;
    // Optional UD- prefix — byte-level: a `rest[..3]` str slice can land
    // inside a multi-byte char and panic (same class as the shard suffix).
    if b.len() >= 3 && b[..3].eq_ignore_ascii_case(b"UD-") {
        i = 3;
    }
    let body = &b[i..];
    let prefix =
        |p: &str| body.len() >= p.len() && body[..p.len()].eq_ignore_ascii_case(p.as_bytes());
    let digits_then_groups = |body: &[u8], mut at: usize, one_or_more: bool| -> Option<usize> {
        // <prefix letters> already consumed; expect one digit, then
        // (_[A-Z0-9]+)+ (or * for MXFP).
        if at >= body.len() || !body[at].is_ascii_digit() {
            return None;
        }
        at += 1;
        let mut groups = 0;
        while at < body.len() && body[at] == b'_' {
            let mut j = at + 1;
            while j < body.len() && (body[j].is_ascii_alphanumeric()) {
                j += 1;
            }
            if j == at + 1 {
                break; // empty group — stop; the remainder must decide
            }
            groups += 1;
            at = j;
        }
        if groups == 0 && one_or_more {
            return None;
        }
        if at == body.len() {
            Some(at)
        } else {
            None
        }
    };
    if prefix("IQ") {
        return digits_then_groups(body, 2, true).is_some();
    }
    if prefix("MXFP") {
        return digits_then_groups(body, 4, false).is_some();
    }
    if prefix("BF16") {
        return i + 4 == rest.len();
    }
    if prefix("F16") {
        return i + 3 == rest.len();
    }
    if prefix("F32") {
        return i + 3 == rest.len();
    }
    if prefix("Q") {
        // "IQ" was checked above and returned — a string starting with "I"
        // can never match the Q branch, so no shadowing is possible.
        return digits_then_groups(body, 1, true).is_some();
    }
    false
}

// ---------------------------------------------------------------------------
// Resolution + driver build (the core-native `provider.ts` role)
// ---------------------------------------------------------------------------

/// The server URL: the stored `llama` credential's `env.LLAMA_BASE_URL`,
/// then the env var, then the upstream default (upstream
/// `credentialServerUrl`/`resolveServerUrl` order).
pub fn llama_server_url(agent_dir: &Path) -> String {
    if let Some(url) = stored_credential_env(agent_dir, "LLAMA_BASE_URL") {
        return url;
    }
    std::env::var("LLAMA_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SERVER_URL.into())
}

/// The bearer key: `--api-key` override (handled by the caller), then the
/// stored/env api key, then `"local"` — the upstream default for a local
/// server (`credential?.key ?? env LLAMA_API_KEY ?? "local"`). A malformed
/// auth.json degrades to `"local"` here on purpose: the llama key is
/// optional (every other provider hard-fails — the local server does not).
pub fn llama_api_key(agent_dir: &Path) -> String {
    crate::auth::resolve_api_key("llama", agent_dir).unwrap_or_else(|_| "local".to_string())
}

fn stored_credential_env(agent_dir: &Path, key: &str) -> Option<String> {
    let raw = std::fs::read_to_string(agent_dir.join("auth.json")).ok()?;
    let data: Value = serde_json::from_str(&raw).ok()?;
    data.pointer("/llama/env")?
        .get(key)?
        .as_str()
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string)
}

/// Upstream `parseHuggingFaceModel`: the quantization is the part after the
/// first `:` FOLLOWING the first `/` (`org/repo:Q4_K_M`).
fn parse_hugging_face_model(value: &str) -> (String, Option<String>) {
    match value.find('/') {
        Some(slash) => match value.find(':').filter(|c| *c > slash) {
            Some(colon) => (
                value[..colon].to_string(),
                Some(value[colon + 1..].to_string()),
            ),
            None => (value.to_string(), None),
        },
        None => (value.to_string(), None),
    }
}

/// The provider entry point (called from `build_provider_keyed`'s `llama`
/// arm via the worker-thread `block_on`): resolve `model_spec` against the
/// router catalog — a catalog hit selects directly (the "cache hit"), a
/// Hugging Face GGUF spec (`org/repo[:QUANT]`) takes the download path (the
/// "cache miss": POST /models + the upstream wait/progress semantics), and
/// anything else is a typed error. Returns the built driver (the OpenAI wire
/// at `{server}/v1`).
pub async fn resolve_driver(
    server_url: &str,
    api_key: &str,
    model_spec: &str,
    on_progress: &(dyn Fn(LlamaProgress) + Send + Sync),
) -> Result<ProviderDriver> {
    let client = LlamaClient::new(server_url, Some(api_key.to_string()))?;
    let inference = llama_inference_url(client.server_url())?;
    let build = |model_id: &str| -> ProviderDriver {
        ProviderDriver::OpenAi(std::sync::Arc::new(OpenAiDriver::new(
            inference.clone(),
            api_key.to_string(),
            model_id.to_string(),
        )))
    };
    let mut catalog = client.list().await?;
    if let Some(entry) = catalog.iter().find(|m| m.id == model_spec) {
        let autoload = router_autoload_enabled(&client, &catalog).await;
        if model_is_selectable(entry, autoload) {
            return Ok(build(&entry.id));
        }
        bail!(
            "model {model_spec} is not selectable at {server_url} (status: {}{})",
            entry.status.value,
            if entry.status.failed == Some(true) {
                ", failed"
            } else {
                ""
            }
        );
    }
    if !model_spec.contains('/') {
        bail!(
            "model {model_spec} is not in the llama.cpp server catalog at {server_url} (GET /models) — \
             pick a catalog model, or pass a Hugging Face GGUF repo (org/repo[:QUANT]) to download it"
        );
    }
    // The download path (upstream index.ts downloadModel, CLI minimal):
    // quantization from the spec, else the HF details (Q4_K_M "recommended",
    // else the first sorted); gated/unreachable → warn + proceed (the CLI
    // has no dialog — upstream asks; HF_TOKEN guidance in the warning).
    let (repository, quantization) = parse_hugging_face_model(model_spec);
    let mut quant = quantization;
    let hf = HfClient::new(find_hugging_face_token());
    match hf.details(&repository).await {
        Ok(details) => {
            if details.gated != Gated::None {
                eprintln!(
                    "[core] llama: {repository} is gated — the llama.cpp server needs HF_TOKEN with access \
                     (https://huggingface.co/{repository})"
                );
            }
            if quant.is_none() {
                quant = details
                    .quantizations
                    .iter()
                    .find(|q| q.name == "Q4_K_M")
                    .or_else(|| details.quantizations.first())
                    .map(|q| q.name.clone());
            }
        }
        Err(e) => {
            eprintln!(
                "[core] llama: Hugging Face details for {repository} unavailable ({e}) — \
                 asking the server to resolve the default quantization"
            );
        }
    }
    let download_id = match &quant {
        Some(q) => format!("{repository}:{q}"),
        None => repository.clone(),
    };
    let reloaded = client
        .download_and_wait(&download_id, &|p| on_progress(p))
        .await?;
    catalog = reloaded;
    match catalog.iter().find(|m| m.id == download_id) {
        // A failed download (catalog-only — no download_failed event) must
        // not build a driver and stream the failed model.
        Some(entry) if entry.status.failed == Some(true) => {
            bail!("{}", load_failure(Some(entry), None));
        }
        Some(entry) => Ok(build(&entry.id)),
        None => {
            bail!("downloaded {download_id} but it is not in the reloaded catalog at {server_url}")
        }
    }
}

/// Builds the llama driver (the `build_provider_keyed` `llama` arm): sync
/// wrapper — the catalog resolution runs on a worker-thread runtime (the
/// oauth.rs `block_on` pattern; the caller may be inside a tokio context).
pub fn build_llama_provider(
    model: &str,
    agent_dir: &Path,
    api_key_override: Option<&str>,
) -> Result<ProviderDriver> {
    let server_url = llama_server_url(agent_dir);
    let api_key = match api_key_override {
        Some(k) => k.to_string(),
        None => llama_api_key(agent_dir),
    };
    let server_url2 = server_url.clone();
    let model = model.to_string();
    block_on_worker(async move {
        resolve_driver(&server_url2, &api_key, &model, &|p: LlamaProgress| {
            eprintln!("[core] llama: {}", progress_line(&p))
        })
        .await
    })
}

// ---------------------------------------------------------------------------
// Unit tests (the deterministic halves: parsing, URLs, selection, quantizers)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_url_strips_hash_search_and_v1_suffix() {
        assert_eq!(
            normalize_server_url("http://127.0.0.1:9931/v1/").unwrap(),
            "http://127.0.0.1:9931"
        );
        assert_eq!(
            normalize_server_url("https://example.com///").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            normalize_server_url("http://host:1234/base?x=1#frag").unwrap(),
            "http://host:1234/base"
        );
        assert!(normalize_server_url("ftp://host").is_err());
        assert!(normalize_server_url("not a url").is_err());
        assert_eq!(
            llama_inference_url("http://127.0.0.1:9931").unwrap(),
            "http://127.0.0.1:9931/v1"
        );
    }

    #[test]
    fn format_bytes_matches_upstream_shape() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.00 KiB");
        assert_eq!(format_bytes(15 * 1024), "15.0 KiB");
        assert_eq!(format_bytes(4 * 1024u64.pow(3)), "4.00 GiB");
    }

    #[test]
    fn progress_line_renders_message_detail_ratio() {
        let p = LlamaProgress {
            message: "Downloading model".into(),
            ratio: Some(0.3),
            detail: Some("1.2 GiB / 4.0 GiB".into()),
        };
        assert_eq!(
            progress_line(&p),
            "Downloading model — 1.2 GiB / 4.0 GiB (30%)"
        );
        let p = LlamaProgress {
            message: "Loading model".into(),
            ratio: None,
            detail: None,
        };
        assert_eq!(progress_line(&p), "Loading model");
    }

    #[test]
    fn parse_load_progress_uses_stage_position() {
        let data = json!({"progress": {
            "current": "load_gpu",
            "stages": ["alloc", "load_gpu", "compute"],
            "value": 0.5
        }});
        let p = parse_load_progress(&data).unwrap();
        assert_eq!(p.message, "Loading load gpu");
        // (index 1 + 0.5) / 3 stages
        assert!((p.ratio.unwrap() - 0.5).abs() < 1e-9);
        let data = json!({"progress": {"stage": "loading"}});
        let p = parse_load_progress(&data).unwrap();
        assert_eq!(p.message, "Loading loading");
        assert_eq!(p.ratio, None);
        assert!(parse_load_progress(&json!({})).is_none());
    }

    #[test]
    fn parse_download_progress_sums_file_entries() {
        // Upstream sums EVERY {done,total} entry (no gguf filter) — the
        // non-gguf entry counts too.
        let data = json!({"progress": {
            "a.gguf": {"done": 100, "total": 200},
            "b.gguf": {"done": 300, "total": 800},
            "c.txt": {"done": 1, "total": 1}
        }});
        let p = parse_download_progress(&data).unwrap();
        assert_eq!(p.message, "Downloading model");
        assert!((p.ratio.unwrap() - 401.0 / 1001.0).abs() < 1e-9);
        assert_eq!(p.detail.as_deref(), Some("401 B / 1001 B"));
        // The bare (non-nested) shape works too.
        let data = json!({"f.gguf": {"done": 5, "total": 10}});
        assert!(parse_download_progress(&data).is_some());
        assert!(parse_download_progress(&json!({"a": {"done": 1}})).is_none());
    }

    #[test]
    fn parse_download_progress_saturates_instead_of_overflowing() {
        // Bug round 1 #5: an adversarial payload (done = u64::MAX) overflowed
        // the sum — a debug panic, a wrapped (garbage) ratio in release.
        let max = 18446744073709551615u64;
        let data = json!({"f.gguf": {"done": max, "total": max}});
        let p = parse_download_progress(&data).unwrap();
        assert_eq!(p.ratio, Some(1.0));
        // Two entries: both sums saturate (MAX + x stays MAX — no wrap).
        let data = json!({
            "a.gguf": {"done": max, "total": 10},
            "b.gguf": {"done": 10, "total": max}
        });
        let p = parse_download_progress(&data).unwrap();
        assert_eq!(p.ratio, Some(1.0));
    }

    #[test]
    fn sse_frame_parser_splits_and_extracts_data() {
        let mut buf = "data: {\"a\":1}\ndata: x\n\ndata: {\"b\":2}\n\nleftove".to_string();
        let frames = parse_sse_frames(&mut buf);
        assert_eq!(frames, vec!["{\"a\":1}\nx", "{\"b\":2}"]);
        assert_eq!(buf, "leftove");
        // A frame without data: lines is dropped.
        let mut buf = "event: ping\n\n".to_string();
        assert!(parse_sse_frames(&mut buf).is_empty());
    }

    #[test]
    fn selectable_follows_upstream_rules() {
        let mk = |value: &str, source: Option<&str>, failed: bool| LlamaModelInfo {
            id: "m".into(),
            status: LlamaModelStatus {
                value: value.into(),
                args: None,
                failed: Some(failed),
                exit_code: None,
                progress: None,
            },
            source: source.map(str::to_string),
            architecture: None,
        };
        assert!(model_is_selectable(&mk("loaded", None, false), false));
        assert!(model_is_selectable(&mk("sleeping", None, false), false));
        assert!(!model_is_selectable(&mk("downloading", None, false), true));
        // Unloaded preset: only with router autoload, never when failed.
        assert!(model_is_selectable(
            &mk("unloaded", Some("preset"), false),
            true
        ));
        assert!(!model_is_selectable(
            &mk("unloaded", Some("preset"), false),
            false
        ));
        assert!(!model_is_selectable(
            &mk("unloaded", Some("preset"), true),
            true
        ));
        assert!(!model_is_selectable(&mk("unloaded", None, false), true));
    }

    #[test]
    fn quantization_matcher_matches_upstream_vectors() {
        // The upstream pattern's own shapes (case-insensitive, anchored end).
        assert_eq!(quantization_of("Q4_K_M"), Some("Q4_K_M".into()));
        assert_eq!(quantization_of("model-Q4_K_M"), Some("Q4_K_M".into()));
        assert_eq!(quantization_of("model.Q4_K_M"), Some("Q4_K_M".into()));
        assert_eq!(quantization_of("q4_k_m"), Some("Q4_K_M".into()));
        assert_eq!(quantization_of("UD-Q4_K_M"), Some("UD-Q4_K_M".into()));
        assert_eq!(quantization_of("IQ2_XXS"), Some("IQ2_XXS".into()));
        assert_eq!(quantization_of("IQ1_S"), Some("IQ1_S".into()));
        assert_eq!(quantization_of("MXFP4"), Some("MXFP4".into()));
        assert_eq!(quantization_of("MXFP4_MOE"), Some("MXFP4_MOE".into()));
        assert_eq!(quantization_of("BF16"), Some("BF16".into()));
        assert_eq!(quantization_of("F32"), Some("F32".into()));
        // Not quantizations.
        assert_eq!(quantization_of("llama-3-2-1b"), None);
        assert_eq!(quantization_of("Q4"), None); // groups required (1+)
        assert_eq!(quantization_of("MXFP"), None); // digit required
        assert_eq!(quantization_of("model-GGUF"), None);
        assert_eq!(quantization_of("Q4_K_M-GGUF"), None); // must be at the end
                                                          // Leftmost match wins: "UD-Q4_K_M" captures with the UD- prefix.
        assert_eq!(quantization_of("repo-UD-Q4_K_M"), Some("UD-Q4_K_M".into()));
    }

    #[test]
    fn shard_suffix_strip() {
        assert_eq!(strip_shard_suffix("model-00001-of-00002"), "model");
        assert_eq!(strip_shard_suffix("model"), "model");
        assert_eq!(
            strip_shard_suffix("model-00001-of-0002"),
            "model-00001-of-0002"
        );
    }

    #[test]
    fn shard_suffix_strip_survives_a_unicode_stem() {
        // Bug round 1 #1: the byte-offset slice (`&stem[len-15..]`) can land
        // inside a multi-byte char — a unicode HF filename used to panic the
        // core (exit 101 via block_on_worker's expect). Here offset len-15
        // (= 2) is the last byte of あ.
        let stem = format!("あ{}", "x".repeat(14)); // 17 bytes
        assert_eq!(strip_shard_suffix(&stem), stem);
        // A unicode stem whose shard suffix starts AT a boundary still
        // strips.
        assert_eq!(strip_shard_suffix("モデル-00001-of-00002"), "モデル");
    }

    #[test]
    fn quantization_of_survives_a_unicode_stem() {
        // Bug round 1 #1 (same class): the UD- prefix check sliced
        // `rest[..3]` — here offset 3 is the last byte of あ ("a" + あ),
        // which panicked. No panic; the stem has no valid quantization.
        assert_eq!(quantization_of("aあQ4_K_M"), None);
        // The UD- branch still works (byte-level compare).
        assert_eq!(quantization_of("UD-Q4_K_M"), Some("UD-Q4_K_M".into()));
        assert_eq!(quantization_of("x-UD-Q4_K_M"), Some("UD-Q4_K_M".into()));
    }

    #[test]
    fn parse_hugging_face_model_splits_after_first_slash() {
        assert_eq!(
            parse_hugging_face_model("org/repo:Q4_K_M"),
            ("org/repo".into(), Some("Q4_K_M".into()))
        );
        assert_eq!(
            parse_hugging_face_model("org/repo"),
            ("org/repo".into(), None)
        );
        // A colon BEFORE the slash is not the quantization separator
        // (upstream: indexOf(":", indexOf("/") + 1)).
        assert_eq!(
            parse_hugging_face_model("or:ga/repo"),
            ("or:ga/repo".into(), None)
        );
    }

    #[test]
    fn payload_error_prefers_the_router_message() {
        assert_eq!(
            payload_error(&json!({"error": {"message": "no such model"}}), "fb"),
            "no such model"
        );
        assert_eq!(payload_error(&json!({}), "fb"), "fb");
        assert_eq!(payload_error(&Value::Null, "fb"), "fb");
    }

    #[test]
    fn rate_limit_delay_parses_the_t_field() {
        // Upstream regex `(?:^|;)t=(\d+)` — `t=` directly after `;` or start.
        assert_eq!(parse_rate_limit_delay("bytes=0;t=42"), Some(42));
        assert_eq!(parse_rate_limit_delay("t=7"), Some(7));
        assert_eq!(parse_rate_limit_delay("no-delay"), None);
        assert_eq!(parse_rate_limit_delay("bytes=0; t=42"), None);
    }

    #[test]
    fn urlencode_keeps_unreserved_and_escapes_rest() {
        assert_eq!(urlencode("a b/c?q"), "a%20b%2Fc%3Fq");
        assert_eq!(urlencode("plain-_.~9"), "plain-_.~9");
    }

    #[tokio::test]
    async fn hf_client_details_miss_is_typed_and_rate_limit_names_the_delay() {
        // A minimal HF mock: known repo (siblings with gguf files), unknown
        // repo → 404, a rate-limited path → 429 + ratelimit header.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                use std::io::{Read, Write};
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while let Ok(n) = sock.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let (status, body, extra_headers) = if req.contains("/api/models/org/known") {
                    (
                        "200 OK",
                        json!({
                            "id": "org/known",
                            "gated": "manual",
                            "siblings": [
                                {"rfilename": "org/known/model-Q8_0.gguf", "size": 800},
                                {"rfilename": "model-Q4_K_M-00001-of-00002.gguf", "size": 400},
                                {"rfilename": "model-Q4_K_M-00002-of-00002.gguf", "size": 600},
                                {"rfilename": "mmproj-Q4_K_M.gguf", "size": 99},
                                {"rfilename": "README.md", "size": 5}
                            ]
                        })
                        .to_string(),
                        String::new(),
                    )
                } else if req.contains("/api/models/org/gated429") {
                    (
                        "429 Too Many Requests",
                        json!({"error": "slow down"}).to_string(),
                        "ratelimit: bytes=0;t=13\r\n".to_string(),
                    )
                } else {
                    (
                        "404 Not Found",
                        json!({"error": "not found"}).to_string(),
                        String::new(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\nconnection: close\r\n{extra_headers}content-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });
        let client = HfClient::with_base_url(None, &format!("http://{addr}"));
        // Cache HIT shape: details parse (gated, quantizations sorted —
        // Q4_K_M first even though Q8_0 is smaller; shard sizes summed;
        // mmproj + non-gguf skipped).
        let details = client.details("org/known").await.unwrap();
        assert_eq!(details.id, "org/known");
        assert_eq!(details.gated, Gated::Manual);
        assert_eq!(
            details.quantizations,
            vec![
                HfQuantization {
                    name: "Q4_K_M".into(),
                    size: Some(1000)
                },
                HfQuantization {
                    name: "Q8_0".into(),
                    size: Some(800)
                },
            ]
        );
        // Cache MISS: 404 → the typed payload error.
        let err = client.details("org/unknown").await.unwrap_err().to_string();
        assert!(err.contains("not found"), "{err}");
        // Rate limit: the delay from the ratelimit header.
        let err = client
            .details("org/gated429")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("retry in 13s"), "{err}");
        drop(server);
    }

    #[tokio::test]
    async fn hf_details_shard_sizes_saturate_instead_of_overflowing() {
        // Bug round 2 #1: shards of the same quantization merge via
        // strip_shard_suffix and their server-controlled `siblings[].size`
        // values are summed — two Q4_K_M shards of size u64::MAX used to
        // overflow-panic (debug) / wrap to a garbage total (release).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            use std::io::{Read, Write};
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            while let Ok(n) = sock.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let body = json!({
                "id": "org/overflow",
                "siblings": [
                    {"rfilename": "model-Q4_K_M-00001-of-00002.gguf", "size": u64::MAX},
                    {"rfilename": "model-Q4_K_M-00002-of-00002.gguf", "size": u64::MAX}
                ]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        let client = HfClient::with_base_url(None, &format!("http://{addr}"));
        let details = client.details("org/overflow").await.unwrap();
        assert_eq!(
            details.quantizations,
            vec![HfQuantization {
                name: "Q4_K_M".into(),
                size: Some(u64::MAX)
            }]
        );
        drop(server);
    }

    #[tokio::test]
    async fn download_wait_is_bounded_by_the_deadline() {
        // Bug round 1 #3: a router that accepts POST /models but never
        // surfaces the model used to poll forever. The test uses a short cap
        // via the injectable deadline (the production bound is
        // DOWNLOAD_WAIT_TIMEOUT — 30 min).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { break };
                std::thread::spawn(move || {
                    use std::io::{Read, Write};
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    while let Ok(n) = sock.read(&mut tmp) {
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let body = if req.starts_with("POST /models ") {
                        json!({"status": "ok"}).to_string()
                    } else {
                        // The requested model NEVER appears — only the
                        // unrelated preset.
                        json!({"data": [{"id": "preset", "status": {"value": "loaded"}}]})
                            .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes());
                    let _ = sock.flush();
                });
            }
        });
        let client = LlamaClient::new(&format!("http://{addr}"), None).unwrap();
        let start = std::time::Instant::now();
        let err = client
            .download_and_wait_within("org/stuck", Duration::from_millis(300), |_| {})
            .await
            .expect_err("a stalled router must surface as a typed error, not a hang");
        let msg = err.to_string();
        assert!(msg.contains("did not progress"), "{msg}");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the wait was not bounded: {:?}",
            start.elapsed()
        );
        drop(server);
    }

    #[test]
    fn watch_request_carries_no_request_timeout() {
        // Bug round 1 #4: reqwest's timeout covers the WHOLE response — the
        // 15 s REQUEST_TIMEOUT would kill the SSE watcher 15 s into any real
        // (multi-GB) download. The watch request must carry no timeout (a
        // >15 s mocked SSE body is too slow for CI; this pins the
        // request-builder seam instead).
        let client = LlamaClient::new("http://127.0.0.1:9931", Some("k".into())).unwrap();
        let watch = client.watch_request().build().unwrap();
        assert_eq!(watch.timeout(), None);
        // Auth still applies (as `send` does).
        assert_eq!(
            watch
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer k")
        );
        // Positive control: the ordinary request path keeps the 15 s.
        let normal = client
            .send(client.client.get(format!("{}/models", client.server_url())))
            .build()
            .unwrap();
        assert_eq!(normal.timeout(), Some(&REQUEST_TIMEOUT));
    }
}
