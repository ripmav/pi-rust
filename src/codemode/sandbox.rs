//! E5S17 (ADR 0007 / D22): the QuickJS sandbox that runs one codemode script.
//!
//! The upstream sandbox runs the script in a QuickJS VM driven by the JS
//! prelude (`prelude.js`, the verbatim upstream `PRELUDE_SOURCE`): the prelude
//! builds the `tools`/`ALL_TOOLS`/`text`/`image`/`exit`/`store`/`load`/`console`
//! surface and talks to the host through one `bridge(kind, a, b, c)` callback.
//! This module is the host side of that bridge, in Rust:
//!
//! - the `Context` is not `Send`, and nested tool calls are async (they run
//!   through the agent-loop pipeline on the tokio side), so the VM lives on a
//!   dedicated driver thread;
//! - the driver posts every call the script issues over a channel; the host
//!   executes it and posts the result back; the driver settles the promise and
//!   drains the job queue (`Ctx::drain_jobs`) so the script continues — the
//!   same message protocol as upstream's worker/inline launchers
//!   (`packages/codemode/src/runtime/protocol.ts`), without the worker.
//!
//! The script only ever sees the prelude surface (no fs/net/timers): the Rust
//! host is the only bridge (the sandbox contract, ADR 0007).

use rquickjs::context::EvalOptions;
use rquickjs::function::{IntoJsFunc, ParamRequirement, Params};
use rquickjs::{Context, FromJs, Function, Object, Runtime, Value};
use serde_json::Value as Json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

/// Upstream `MAX_STORE_VALUE_CHARS` / `MAX_STORE_TOTAL_CHARS` / `MAX_OUTPUT_CHARS`
/// / `MAX_OUTPUT_ITEMS` are baked into the prelude; the host mirrors the output
/// budget check for the truncation pass (`execute.rs`).
pub const MEMORY_LIMIT_BYTES: usize = 256 * 1024 * 1024;
/// Upstream `INLINE_MAX_STACK_SIZE`: recursion ~1,000 calls deep, trips well
/// before the host stack overflows (the deep-recursion probe confirms a
/// catchable `RangeError`).
pub const MAX_STACK_SIZE: usize = 256 * 1024;

/// One output item the script produced (`text()`/`console.*`/`image()`).
#[derive(Debug, Clone)]
pub enum OutputItem {
    Text { text: String, console: bool },
    Image { data: String, mime: String },
}

/// A nested call the script issued (upstream `CodemodeNestedCall`).
#[derive(Debug, Clone)]
pub struct CallRecord {
    /// Internal call id (the host renders it as `<codemode call id>/<n>`).
    pub id: i64,
    pub name: String,
    /// Compact JSON preview of the arguments, truncated for display.
    pub args: String,
    pub status: CallStatus,
    pub duration_ms: Option<u128>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallStatus {
    Ok,
    Error,
    Cancelled,
}

/// How a script run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeKind {
    /// The script finished (ok or a script error — see `ok`).
    Script,
    /// The interrupt handler tripped (deadline or abort); uncatchable in JS.
    Interrupted,
    /// The VM failed outside the script's control (a bridge/sandbox error).
    Sandbox,
}

/// The JSON error of a failed script (upstream `ScriptErrorJson`).
#[derive(Debug, Clone)]
pub struct ScriptError {
    pub name: Option<String>,
    pub message: String,
    pub stack: Option<String>,
}

/// Everything the driver learned about one run.
#[derive(Debug, Clone)]
pub struct ScriptOutcome {
    pub kind: OutcomeKind,
    pub ok: bool,
    /// JSON of the returned value (success only).
    pub value: Option<String>,
    pub error: Option<ScriptError>,
    /// JSON array of `[key, json]` / `[key]` store writes (success only).
    pub writes: Option<String>,
    pub output: Vec<OutputItem>,
    pub calls: Vec<CallRecord>,
}

/// What the driver asks the host to run (a tool or a `models.*` global). The
/// driver settles the call by its own id (one call in flight at a time), so
/// the host does not echo an id back.
#[derive(Debug, Clone)]
pub struct HostCall {
    /// `"tool"` or `"global"` (upstream `target`).
    pub target: String,
    pub name: String,
    /// JSON arguments (the prelude spreads them as a JSON array).
    pub args: Option<String>,
}

/// A message from the driver thread to the host: run this call (a tool or a
/// `models.*` global). The host answers each over `res_rx`; when the driver
/// thread ends it drops the sender, so the host's `recv()` returns `None`.
pub enum DriverMsg {
    Call(HostCall),
}

/// A message from the host back to the driver: settle the call the driver is
/// waiting on.
pub struct HostSettle {
    pub ok: bool,
    /// JSON payload (ok) or the error message (error); `None` resolves the
    /// promise to `undefined` (e.g. `models.getModelOfType` for an unknown id).
    pub payload: Option<String>,
}

/// The `bridge` callback state: the prelude calls `bridge(kind, a, b, c)` with
/// primitives only; the callback records the message and returns (it must not
/// re-enter the VM or block — the driver loop does the channel I/O).
struct Bridge(Arc<Mutex<Vec<BridgeMsg>>>);

enum BridgeMsg {
    Call {
        id: i64,
        target: String,
        name: String,
        args: Option<String>,
    },
    Output(OutputItem),
    Done {
        ok: bool,
        payload: Option<String>,
        writes: Option<String>,
    },
}

fn opt_str(params: &Params, i: usize) -> Option<String> {
    let v = params.arg(i)?;
    if v.is_undefined() || v.is_null() {
        return None;
    }
    String::from_js(params.ctx(), v).ok()
}

impl<'js> IntoJsFunc<'js, ()> for Bridge {
    fn param_requirements() -> ParamRequirement {
        ParamRequirement::any()
    }
    fn call<'a>(&self, params: Params<'a, 'js>) -> rquickjs::Result<Value<'js>> {
        let ctx = params.ctx();
        let kind = opt_str(&params, 0).unwrap_or_default();
        let mut q = self.0.lock().unwrap();
        match kind.as_str() {
            "call" | "global" => {
                let id = params.arg(1).and_then(|v| v.as_int()).unwrap_or(0) as i64;
                let name = opt_str(&params, 2).unwrap_or_default();
                let args = opt_str(&params, 3);
                q.push(BridgeMsg::Call {
                    id,
                    target: if kind == "global" { "global" } else { "tool" }.into(),
                    name,
                    args,
                });
            }
            "output" => {
                let sub = opt_str(&params, 1).unwrap_or_default();
                let text = opt_str(&params, 2).unwrap_or_default();
                let mime = opt_str(&params, 3);
                let item = if sub == "image" {
                    OutputItem::Image {
                        data: text,
                        mime: mime.unwrap_or_default(),
                    }
                } else {
                    OutputItem::Text {
                        text,
                        console: sub == "console",
                    }
                };
                q.push(BridgeMsg::Output(item));
            }
            "done" => {
                let ok = params.arg(1).and_then(|v| v.as_bool()).unwrap_or(false);
                let payload = opt_str(&params, 2);
                let writes = opt_str(&params, 3);
                q.push(BridgeMsg::Done {
                    ok,
                    payload,
                    writes,
                });
            }
            _ => {}
        }
        Ok(Value::new_undefined(ctx.clone()))
    }
}

/// The script + tool table + globals + store snapshot the driver runs with
/// (upstream `VmStartData`).
pub struct ScriptSpec {
    /// The script with any `// @options:` line stripped (line numbers kept).
    pub code: String,
    /// `[{ name, jsName, description }]` (upstream `toolsJson`).
    pub tools: Vec<Json>,
    /// `[{ name, spread }]` (upstream `globalsJson`).
    pub globals: Vec<Json>,
    /// `{ key: jsonText }` — the `load()` snapshot (upstream `storeJson`).
    pub store: Json,
}

/// Run one script on the calling thread (a dedicated driver thread). Blocks
/// until the script settles, is interrupted (`stop`), or the VM crashes.
///
/// `req_tx` carries calls to the host (the host answers each over `res_rx`);
/// `stop` is the interrupt flag the host raises on a deadline or abort. The
/// return value is the full outcome (output, call records, result).
pub fn run_driver(
    spec: ScriptSpec,
    stop: Arc<AtomicBool>,
    req_tx: tokio::sync::mpsc::UnboundedSender<DriverMsg>,
    res_rx: mpsc::Receiver<HostSettle>,
) -> ScriptOutcome {
    let prelude = include_str!("prelude.js");
    let tools_json = Json::Array(spec.tools.clone());
    let globals_json = Json::Array(spec.globals.clone());

    let queue: Arc<Mutex<Vec<BridgeMsg>>> = Arc::new(Mutex::new(Vec::new()));
    let mut outcome = ScriptOutcome {
        kind: OutcomeKind::Script,
        ok: false,
        value: None,
        error: None,
        writes: None,
        output: Vec::new(),
        calls: Vec::new(),
    };

    let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            outcome.kind = OutcomeKind::Sandbox;
            outcome.error = Some(ScriptError {
                name: Some("Error".into()),
                message: format!("Failed to create the QuickJS runtime: {e}"),
                stack: None,
            });
            return outcome;
        }
    };
    rt.set_memory_limit(MEMORY_LIMIT_BYTES);
    rt.set_max_stack_size(MAX_STACK_SIZE);
    {
        let stop = stop.clone();
        rt.set_interrupt_handler(Some(Box::new(move || stop.load(Ordering::SeqCst))));
    }

    let ctx = match Context::full(&rt) {
        Ok(ctx) => ctx,
        Err(e) => {
            outcome.kind = OutcomeKind::Sandbox;
            outcome.error = Some(ScriptError {
                name: Some("Error".into()),
                message: format!("Failed to create the QuickJS context: {e}"),
                stack: None,
            });
            return outcome;
        }
    };

    let drive_result = ctx.with(|ctx| {
        drive(
            ctx,
            prelude,
            &spec,
            &tools_json,
            &globals_json,
            &queue,
            &stop,
            &req_tx,
            &res_rx,
        )
    });
    match drive_result {
        Ok(o) => o,
        Err(e) => {
            outcome.kind = OutcomeKind::Sandbox;
            outcome.error = Some(ScriptError {
                name: Some("Error".into()),
                message: format!("Sandbox host failed: {e}"),
                stack: None,
            });
            outcome
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drive<'js>(
    ctx: rquickjs::Ctx<'js>,
    prelude: &str,
    spec: &ScriptSpec,
    tools_json: &Json,
    globals_json: &Json,
    queue: &Arc<Mutex<Vec<BridgeMsg>>>,
    stop: &Arc<AtomicBool>,
    req_tx: &tokio::sync::mpsc::UnboundedSender<DriverMsg>,
    res_rx: &mpsc::Receiver<HostSettle>,
) -> rquickjs::Result<ScriptOutcome> {
    let mut outcome = ScriptOutcome {
        kind: OutcomeKind::Script,
        ok: false,
        value: None,
        error: None,
        writes: None,
        output: Vec::new(),
        calls: Vec::new(),
    };

    let bridge = Function::new(ctx.clone(), Bridge(queue.clone()))?;
    let mut prelude_opts = EvalOptions::default();
    prelude_opts.filename = Some("codemode-prelude.js".into());
    let prelude_fn = ctx.eval_with_options::<Function, _>(prelude, prelude_opts)?;
    let api = prelude_fn.call::<(Function, String, String, String), Object>((
        bridge,
        tools_json.to_string(),
        globals_json.to_string(),
        spec.store.to_string(),
    ))?;
    let settle = api.get::<_, Function>("settle")?;
    let run = api.get::<_, Function>("run")?;
    let stalled = api.get::<_, Function>("stalled")?;

    // Upstream: the prefix shares the script's first line so reported line
    // numbers match the script as written.
    let script_src = format!("(async (tools, console) => {{{}\n}})", spec.code);
    let mut script_opts = EvalOptions::default();
    script_opts.filename = Some("codemode.js".into());
    let script_fn = ctx.eval_with_options::<Function, _>(script_src.as_str(), script_opts)?;

    // Start the script; it runs until it awaits a call, finishes, or the
    // interrupt trips.
    if let Err(e) = run.call::<(Function,), ()>((script_fn,)) {
        // Bug 4 (WP9 review): the interrupt tripped DURING the initial run —
        // the common timeout shape, a script that loops before its first
        // await. QuickJS surfaces the cut as an error from `run.call`, but it
        // is the interrupt, not a script error: classify it like the
        // drain_jobs path (`Interrupted`) so the host reports the timeout
        // instead of "Exception generated by QuickJS" (the model could not
        // tell a timeout from an engine fault and retried the same runaway
        // script). Keep what the script reported before the cut — partial
        // output; calls issued but never awaited are cancelled, like the
        // done path.
        if stop.load(Ordering::SeqCst) {
            outcome.kind = OutcomeKind::Interrupted;
            let msgs: Vec<BridgeMsg> = queue.lock().unwrap().drain(..).collect();
            for m in msgs {
                match m {
                    BridgeMsg::Output(item) => outcome.output.push(item),
                    BridgeMsg::Call { id, name, args, .. } => outcome.calls.push(CallRecord {
                        id,
                        name,
                        args: preview_args(args.as_deref()),
                        status: CallStatus::Cancelled,
                        duration_ms: None,
                        error: None,
                    }),
                    BridgeMsg::Done { .. } => {}
                }
            }
            return Ok(outcome);
        }
        // A syntax/runtime error in the script body itself.
        return Ok(script_error_outcome(&ctx, &mut outcome, e));
    }

    // Drive: drain jobs, collect what the script reported, service the calls
    // it issued, repeat until it settles.
    loop {
        if stop.load(Ordering::SeqCst) {
            outcome.kind = OutcomeKind::Interrupted;
            break;
        }
        if let Err(job_err) = ctx.drain_jobs() {
            // A job threw (the prelude catches script rejections, so this is
            // an interrupt or an engine-level failure).
            if stop.load(Ordering::SeqCst) {
                outcome.kind = OutcomeKind::Interrupted;
            } else {
                outcome.kind = OutcomeKind::Sandbox;
                let msg = job_err.to_string();
                outcome.error = Some(ScriptError {
                    name: Some("Error".into()),
                    message: msg,
                    stack: None,
                });
            }
            break;
        }

        let msgs: Vec<BridgeMsg> = queue.lock().unwrap().drain(..).collect();
        let has_done = msgs.iter().any(|m| matches!(m, BridgeMsg::Done { .. }));
        let mut calls: Vec<(i64, String, String, Option<String>)> = Vec::new();
        for m in msgs {
            match m {
                BridgeMsg::Output(item) => outcome.output.push(item),
                BridgeMsg::Done {
                    ok,
                    payload,
                    writes,
                } => {
                    outcome.ok = ok;
                    if !ok {
                        // payload is the JSON error object.
                        outcome.error = parse_script_error(payload.as_deref());
                    }
                    outcome.value = payload;
                    outcome.writes = writes;
                }
                BridgeMsg::Call {
                    id,
                    target,
                    name,
                    args,
                } => {
                    calls.push((id, target, name, args));
                }
            }
        }
        // A `done` in this batch means the script ended: any call issued in
        // the same batch was never awaited — upstream cancels it (it must not
        // run after the script settled).
        if has_done {
            for (id, _t, name, args) in &calls {
                outcome.calls.push(CallRecord {
                    id: *id,
                    name: name.clone(),
                    args: preview_args(args.as_deref()),
                    status: CallStatus::Cancelled,
                    duration_ms: None,
                    error: None,
                });
            }
            break;
        }
        if calls.is_empty() {
            // Nothing issued and not finished: a promise that can never
            // settle (the prelude reports it through `stalled`).
            let _ = stalled.call::<(), ()>(());
            let msgs2: Vec<BridgeMsg> = queue.lock().unwrap().drain(..).collect();
            let mut progressed = false;
            for m in msgs2 {
                match m {
                    BridgeMsg::Output(item) => {
                        outcome.output.push(item);
                        progressed = true;
                    }
                    BridgeMsg::Done {
                        ok,
                        payload,
                        writes,
                    } => {
                        outcome.ok = ok;
                        if !ok {
                            outcome.error = parse_script_error(payload.as_deref());
                        }
                        outcome.value = payload;
                        outcome.writes = writes;
                        progressed = true;
                    }
                    BridgeMsg::Call {
                        id,
                        target,
                        name,
                        args,
                    } => {
                        calls.push((id, target, name, args));
                        progressed = true;
                    }
                }
            }
            if !progressed {
                // Genuinely stuck with nothing to do.
                break;
            }
            if !calls.is_empty() {
                // Fall through to service the calls below (continue).
            } else {
                continue;
            }
        }

        // Service each issued call: post it, wait for the host's answer,
        // settle the promise.
        for (id, target, name, args) in calls {
            let started = std::time::Instant::now();
            let _ = req_tx.send(DriverMsg::Call(HostCall {
                target,
                name: name.clone(),
                args: args.clone(),
            }));
            let host_msg = res_rx.recv().ok();
            let (ok, payload): (bool, Option<String>) = match host_msg {
                Some(m) => (m.ok, m.payload),
                None => (false, Some("host unavailable".to_string())),
            };
            let duration_ms = started.elapsed().as_millis();
            if ok {
                outcome.calls.push(CallRecord {
                    id,
                    name,
                    args: preview_args(args.as_deref()),
                    status: CallStatus::Ok,
                    duration_ms: Some(duration_ms),
                    error: None,
                });
            } else {
                outcome.calls.push(CallRecord {
                    id,
                    name,
                    args: preview_args(args.as_deref()),
                    status: CallStatus::Error,
                    duration_ms: Some(duration_ms),
                    error: payload.clone(),
                });
            }
            let _ = settle.call::<(i64, bool, Option<&str>, Option<&str>), ()>((
                id,
                ok,
                payload.as_deref(),
                None,
            ));
        }
    }

    // Calls the script left running when it was interrupted are cancelled.
    Ok(outcome)
}

/// Parse the prelude's JSON error object (`{ name?, message, stack? }`).
fn parse_script_error(payload: Option<&str>) -> Option<ScriptError> {
    let payload = payload?;
    let v: Json = serde_json::from_str(payload).ok()?;
    let message = v
        .get("message")
        .and_then(Json::as_str)
        .unwrap_or(payload)
        .to_string();
    Some(ScriptError {
        name: v.get("name").and_then(Json::as_str).map(str::to_string),
        message,
        stack: v.get("stack").and_then(Json::as_str).map(str::to_string),
    })
}

/// Upstream `previewArgs`: compact JSON truncated to 200 chars.
fn preview_args(args: Option<&str>) -> String {
    let s = args.unwrap_or("");
    const MAX: usize = 200;
    if s.chars().count() > MAX {
        let mut out: String = s.chars().take(MAX - 3).collect();
        out.push_str("...");
        out
    } else {
        s.to_string()
    }
}

/// A script-body error surfaced by `run.call` (the prelude's `run` catches
/// synchronous throws and reports them through `done`, so this is the rare
/// path where the eval/call itself failed).
fn script_error_outcome<'js>(
    _ctx: &rquickjs::Ctx<'js>,
    outcome: &mut ScriptOutcome,
    e: rquickjs::Error,
) -> ScriptOutcome {
    outcome.kind = OutcomeKind::Script;
    outcome.ok = false;
    outcome.error = Some(ScriptError {
        name: Some("Error".into()),
        message: e.to_string(),
        stack: None,
    });
    outcome.clone()
}
