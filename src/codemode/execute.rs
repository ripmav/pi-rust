//! E5S17: the Rust host of the codemode sandbox — the tool bridge, `models.*`,
//! `store()`/`load()`, and the result formatting (the port of upstream
//! `extensions/codemode/execute.ts` + `tool.ts`'s description pieces).
//!
//! One script run: parse `// @options:`, build the callable-tool table +
//! `models` globals + the `load()` store snapshot, run the script on a
//! dedicated driver thread ([`super::sandbox`]), service the calls it issues
//! (nested tool calls through [`crate::agent::execute_tool_call`] — the full
//! agent-loop pipeline: validation, `tool_call`/`tool_result` hooks, permission
//! checks; `models.*` against the registry), then format the output exactly the
//! way upstream does (the `==> text N/M <==` headers, the `<console_output>`
//! block, the image temp-file labels, the token-budget truncation, the
//! "Script completed/failed" header).

use super::sandbox::{
    self, CallStatus, DriverMsg, HostCall, HostSettle, OutcomeKind, OutputItem, ScriptOutcome,
    ScriptSpec,
};
use super::{to_identifier, CODEMODE_STORE_ENTRY_TYPE};
use crate::agent::{execute_tool_call, merged_tool_defs, Core};
use crate::tools::ExecResult;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Weak};
use std::time::{Duration, Instant};

/// Upstream `DEFAULT_MAX_OUTPUT_TOKENS`.
const DEFAULT_MAX_OUTPUT_TOKENS: i64 = 10_000;
/// Upstream `CHARS_PER_TOKEN` (the output budget is in estimated tokens).
const CHARS_PER_TOKEN: i64 = 4;
/// Bug 3 (WP9 review): the `code` cap. The `tool_call` decision line carries
/// the full `code`, and every NDJSON peer rejects a line over its 1 MB cap
/// (sidecar `MAX_LINE`, pi-ext `process.rs`) with an unmatched `{id: null}`
/// response — the core would wait out the 30 s init timeout and degrade the
/// whole bridge (extension tools lost, exit 3). The cap keeps the serialized
/// decision under that limit with room for JSON escaping, and rejects
/// oversized scripts with a clear error instead.
const MAX_CODE_BYTES: usize = 512 * 1024;
/// Bug round 3 (Windows deep fix): the non-tokio deadline thread checks the
/// deadline and the call-done flag this often. A plain sleep-until-deadline
/// thread would outlive a call that settles early (a leaked thread per
/// nested call); the tick bounds that lifetime, at the cost of that much
/// deadline precision.
const DEADLINE_TICK: Duration = Duration::from_millis(25);
// Upstream `ARGS_PREVIEW_CHARS` / `ERROR_PREVIEW_CHARS` live in the sandbox
// (call records); the model-call cost is not tracked here (classifiers are
// E5S11).

/// The typed error `models.classify()` / `models.generateImages()` reject with
/// until E5S11 ports the classifier/image runtime (the task: a typed JS error
/// naming E5S11, never a stubbed result).
const E5S11_CLASSIFY: &str = "models.classify() is not available in pi-rust yet: the classifier runtime (upstream ModelRegistry.classify) is tracked as E5S11 and has no stub here. Use models.getModelsOfType(\"classifier\") to list the catalog classifiers.";
const E5S11_IMAGES: &str = "models.generateImages() is not available in pi-rust yet: the image-generation runtime (upstream ModelRegistry.generateImages) is tracked as E5S11 and has no stub here. Use models.getModelsOfType(\"image\") to list the catalog image models.";

/// Bug 1 (WP9 review): raises the sandbox interrupt flag when the host future
/// ends — for ANY reason, cancellation included (the TUI-cancel shape is
/// dropping the future; nothing else reaches the VM). The driver thread holds
/// its own `stop` clone, so the flag itself never drops while the VM lives;
/// this guard drops with the host future and cuts the VM — a runaway script
/// with no `timeout_ms` cannot leak the driver thread and burn CPU forever
/// (the docs' "hangs until the run is interrupted" becomes true).
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Run one codemode script. Never aborts the run: a script failure (bad
/// options, a script error, a timeout, a sandbox failure) is an error tool
/// result that keeps the partial output, like upstream.
pub async fn execute(ctx: &Core, tool_call_id: &str, input: &Value) -> ExecResult {
    let started = Instant::now();
    let code_raw = match input.get("code").and_then(Value::as_str) {
        Some(c) => c,
        None => return ExecResult::err("codemode input needs a `code` string".into()),
    };
    // Bug 3 (WP9 review): cap the input at validation — see MAX_CODE_BYTES.
    if code_raw.len() > MAX_CODE_BYTES {
        return ExecResult::err(format!(
            "codemode input too large: `code` is {} bytes, over the {MAX_CODE_BYTES}-byte limit. A script is source code, not a data carrier — write large data to a file with a tool and read it back from the script instead of embedding it.",
            code_raw.len()
        ));
    }
    // Upstream executeCodemode line 1: parseCodemodeSource.
    let parsed = match super::parse_source(code_raw) {
        Ok(p) => p,
        Err(e) => return ExecResult::err(format!("Script error:\n{e}")),
    };

    let timeout_ms = parsed.timeout_ms;
    let max_output_tokens = parsed.max_output_tokens;
    let defs = merged_tool_defs(ctx);
    let tools_json = callable_tools_json(&defs);
    // E5S17 follow-up (Windows mitigation): the tools that declare a `timeout`
    // input parameter (seconds) — a nested call to one carries an injected
    // default derived from the script's `timeout_ms` (see
    // `inject_default_timeout`).
    let timeout_tools: Arc<HashSet<String>> = Arc::new(
        defs.iter()
            .filter_map(|t| {
                let name = t.get("name").and_then(Value::as_str)?;
                t.get("parameters")
                    .and_then(|p| p.get("properties"))
                    .and_then(|props| props.get("timeout"))
                    .is_some()
                    .then(|| name.to_string())
            })
            .collect(),
    );
    // E5S17 gap 1: the tools that declare an `outputSchema` (upstream
    // `tool.outputSchema`) — the bridge resolves their structured content,
    // not their text.
    let output_schemas: Arc<HashMap<String, Value>> = Arc::new(
        defs.iter()
            .filter_map(|t| {
                let name = t.get("name").and_then(Value::as_str)?;
                Some((name.to_string(), t.get("outputSchema").cloned()?))
            })
            .collect(),
    );
    let globals = models_globals();
    let store = load_store(ctx);
    let spec = ScriptSpec {
        code: parsed.code,
        tools: tools_json,
        globals,
        store,
    };

    // The driver thread owns the VM; the host services its calls. `stop` is
    // the interrupt flag (the deadline raises it; the VM's interrupt handler
    // polls it, so a runaway script is cut off).
    let (req_tx, mut req_rx) = tokio::sync::mpsc::unbounded_channel::<DriverMsg>();
    let (res_tx, res_rx) = mpsc::channel::<HostSettle>();
    let stop = Arc::new(AtomicBool::new(false));
    // Bug 1 (WP9 review): the VM is cut whenever the host future ends, for any
    // reason — the guard drops with the future (cancellation included).
    let _stop_on_drop = StopOnDrop(stop.clone());
    let stop_drv = stop.clone();
    let handle = std::thread::spawn(move || sandbox::run_driver(spec, stop_drv, req_tx, res_rx));

    let deadline = timeout_ms.map(|t| Instant::now() + Duration::from_millis(t.max(1) as u64));
    let mut timed_out = false;
    // Shared across the spawned dispatch tasks (the deadline path spawns —
    // bug round 2): the numbering must stay monotonic over the whole run.
    let seq = Arc::new(AtomicI64::new(0));
    loop {
        let msg = if timed_out {
            // The deadline tripped: wait for the driver to notice `stop` and
            // settle (it drops the sender when the thread ends).
            req_rx.recv().await
        } else if let Some(dl) = deadline {
            match tokio::time::timeout_at(tokio::time::Instant::from_std(dl), req_rx.recv()).await {
                Ok(m) => m,
                Err(_) => {
                    stop.store(true, Ordering::SeqCst);
                    timed_out = true;
                    continue;
                }
            }
        } else {
            req_rx.recv().await
        };
        match msg {
            Some(DriverMsg::Call(call)) => {
                // Bug 2 (WP9 review): the deadline covers the in-flight call
                // too — otherwise a nested call without its own timeout (an
                // interactive permission prompt, a hung tool) hangs forever
                // despite `timeout_ms` (the VM idles on `res_rx`, where the
                // interrupt handler cannot fire). A call arriving after the
                // deadline is not started at all (the deadline race polls the
                // dispatch before the deadline branch, so the past-deadline
                // gate must be explicit).
                let (ok, payload) = match deadline {
                    None => {
                        dispatch(
                            ctx,
                            tool_call_id,
                            &call,
                            &seq,
                            &output_schemas,
                            &timeout_tools,
                            timeout_ms,
                        )
                        .await
                    }
                    Some(dl) => {
                        if Instant::now() >= dl {
                            stop.store(true, Ordering::SeqCst);
                            timed_out = true;
                            call_timeout_settle(timeout_ms)
                        } else {
                            // Bug round 3 (Windows deep fix): the dispatch
                            // runs on its OWN blocking-pool thread — the
                            // dispatch future is cyclic (execute → dispatch →
                            // execute_tool_call → run_tool → execute) and
                            // carries no `Send` bound, so it runs through
                            // `Handle::block_on`; a blocking-pool thread is
                            // not a worker, so the host task always yields on
                            // ANY worker count — and the deadline races it.
                            //
                            // The deadline signal must NOT be a tokio timer.
                            // Round 2 raced `sleep_until` here and Windows CI
                            // STILL let the nested call run to completion
                            // (`sleep 8` with `timeout_ms: 1000` took 8.3 s):
                            // on Windows the child-pipe I/O (tokio's
                            // `io::blocking` wrapper, process/windows.rs — vs
                            // the epoll pipes on Unix) keeps the runtime timer
                            // from advancing until the child exits, so the
                            // timer never fires mid-call. The signal below is
                            // a real OS thread (std::thread, no tokio runtime)
                            // that sleeps until the deadline and sends on a
                            // oneshot: the send wakes the parked `select!`
                            // task through its WAKER — the task scheduler, not
                            // the timer driver — so a free worker thread polls
                            // it and the cut lands at the deadline even while
                            // the child-pipe I/O is in flight. The `call_done`
                            // flag ends the thread shortly after the call
                            // settles (no leaked thread per call); the tick
                            // bounds the deadline precision at DEADLINE_TICK.
                            // The orphaned dispatch (and its child) die with
                            // the process — the documented cancel semantics.
                            //
                            // Bug round 4 (Windows): the channel-wake alone did
                            // NOT cut the real child-pipe e2e on Windows — the
                            // in-flight child-pipe I/O keeps task wakes from
                            // being polled (timer OR channel), so the cut there
                            // comes from the injected nested-call timeout (see
                            // `inject_default_timeout`) enforced by the bash
                            // tool's OS-level watchdog (tools.rs `run_shell`),
                            // which kills the child independently of the
                            // runtime. The channel-wake remains the deadline
                            // mechanism on Linux/macOS and for tools without
                            // their own timeout.
                            let rt_handle = tokio::runtime::Handle::current();
                            let weak = ctx.self_weak.clone();
                            let id = tool_call_id.to_string();
                            let schemas = Arc::clone(&output_schemas);
                            let seq2 = Arc::clone(&seq);
                            let timeout_tools2 = Arc::clone(&timeout_tools);
                            let mut worker = tokio::task::spawn_blocking(move || {
                                rt_handle.block_on(async move {
                                    // The core cannot drop under a running
                                    // script (the agent task holds the
                                    // Arc<Core> and awaits this execute) — the
                                    // defensive branch only.
                                    let Some(ctx) = weak.get().and_then(Weak::upgrade) else {
                                        return (
                                            false,
                                            Some("Tool call failed: the core is gone".to_string()),
                                        );
                                    };
                                    dispatch(
                                        &ctx,
                                        &id,
                                        &call,
                                        &seq2,
                                        &schemas,
                                        &timeout_tools2,
                                        timeout_ms,
                                    )
                                    .await
                                })
                            });
                            let (dl_tx, mut dl_rx) = tokio::sync::oneshot::channel::<()>();
                            let call_done = Arc::new(AtomicBool::new(false));
                            let thread_done = Arc::clone(&call_done);
                            std::thread::spawn(move || {
                                loop {
                                    if Instant::now() >= dl {
                                        let _ = dl_tx.send(());
                                        return;
                                    }
                                    if thread_done.load(Ordering::SeqCst) {
                                        return; // the call settled first — no signal needed
                                    }
                                    std::thread::sleep(DEADLINE_TICK);
                                }
                            });
                            let outcome = tokio::select! {
                                biased;
                                // Completion wins ties — the old `timeout_at`
                                // polled the inner future first, too.
                                r = &mut worker => match r {
                                    Ok(pair) => pair,
                                    Err(e) => panic!("codemode nested call failed: {e}"),
                                },
                                _ = &mut dl_rx => {
                                    stop.store(true, Ordering::SeqCst);
                                    timed_out = true;
                                    call_timeout_settle(timeout_ms)
                                }
                            };
                            call_done.store(true, Ordering::SeqCst);
                            // The deadline branch leaves the dispatch orphaned
                            // (a running blocking task is not cancellable — it
                            // finishes or dies with the process); the abort
                            // only spares a not-yet-started one.
                            worker.abort();
                            outcome
                        }
                    }
                };
                let _ = res_tx.send(HostSettle { ok, payload });
            }
            None => break,
        }
    }
    let outcome = match handle.join() {
        Ok(o) => o,
        Err(_) => {
            return ExecResult::err(
                "Script failed\nOutput:\n\nScript sandbox failed: the script driver crashed".into(),
            )
        }
    };

    // Upstream: a successful script appends its store writes as a
    // `codemode-store` custom entry.
    if outcome.ok {
        if let Some(writes) = outcome.writes.as_deref() {
            save_store(ctx, writes);
        }
    }
    format_result(
        ctx,
        &outcome,
        tool_call_id,
        started,
        max_output_tokens,
        timeout_ms,
        timed_out,
    )
}

/// The settle of a nested call cut by the script deadline (bug 2): the call
/// never completes — the script is interrupted right after (the driver sees
/// `stop` at the top of its loop).
fn call_timeout_settle(timeout_ms: Option<i64>) -> (bool, Option<String>) {
    (
        false,
        Some(format!(
            "Tool call timed out: the script's timeout_ms ({} ms) passed while the call was in flight",
            timeout_ms.unwrap_or(0)
        )),
    )
}

// ---------------------------------------------------------------------------
// The callable-tool table + the models globals
// ---------------------------------------------------------------------------

/// The tools a script may call: the model's declared set minus codemode itself
/// (upstream `getCodemodeCallableTools`). The prelude exposes each as
/// `tools.<jsName>`; a call routes through `execute_tool_call` (the full
/// pipeline), so built-in, MCP, and extension tools all work.
fn callable_tools_json(defs: &[Value]) -> Vec<Value> {
    defs.iter()
        .filter(|t| t.get("name").and_then(Value::as_str) != Some(super::CODEMODE_TOOL_NAME))
        .filter_map(|t| {
            let name = t.get("name").and_then(Value::as_str)?;
            Some(json!({
                "name": name,
                "jsName": to_identifier(name),
                "description": t.get("description").and_then(Value::as_str).unwrap_or(""),
            }))
        })
        .collect()
}

/// The `models.*` globals (upstream `createModelGlobals`'s names). The prelude
/// groups `a.b` names into a frozen `models` namespace.
fn models_globals() -> Vec<Value> {
    [
        "models.getModelsOfType",
        "models.getAvailableOfType",
        "models.getModelOfType",
        "models.classify",
        "models.generateImages",
    ]
    .iter()
    .map(|n| json!({"name": n, "spread": true}))
    .collect()
}

// ---------------------------------------------------------------------------
// Call dispatch (the tool bridge + models.*)
// ---------------------------------------------------------------------------

async fn dispatch(
    ctx: &Core,
    tool_call_id: &str,
    call: &HostCall,
    seq: &AtomicI64,
    output_schemas: &HashMap<String, Value>,
    timeout_tools: &HashSet<String>,
    timeout_ms: Option<i64>,
) -> (bool, Option<String>) {
    if call.target == "global" {
        return models_call(ctx, call);
    }
    // A nested tool call: the normal pipeline (upstream `ctx.executeTool`).
    let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
    let nested_id = format!("{tool_call_id}/{n}");
    // The prelude spreads a tool's single args object as the JSON payload.
    let mut input: Value = call
        .args
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    // E5S17 follow-up (Windows mitigation): bound a nested shell call with
    // the tool's own timeout — enforced by its OS-level watchdog (tools.rs
    // `run_shell`), the mechanism that reliably fires on Windows.
    inject_default_timeout(&mut input, timeout_tools.contains(&call.name), timeout_ms);
    match execute_tool_call(ctx, &nested_id, &call.name, &input, false).await {
        Ok((trm, _)) => tool_result_to_script(&call.name, &trm, output_schemas.get(&call.name)),
        Err(msg) => (false, Some(msg)),
    }
}

/// The shell tools' maximum timeout (`parse_shell_timeout`: 2^31-1 ms — JS
/// prints the maximum as 2147483.647 s): the cap for an injected default.
const INJECTED_TIMEOUT_MAX_SECS: f64 = 2_147_483.647;

/// E5S17 follow-up (Windows mitigation): the script deadline cannot preempt
/// an in-flight nested call on Windows (docs/codemode.md's platform note),
/// but the shell tools enforce their OWN `timeout` input (seconds) — and,
/// since bug round 4, enforce it with an OS-level watchdog (a non-tokio
/// thread kills the child by PID: the one mechanism that reliably fires on
/// Windows, where the child-pipe I/O keeps the runtime timer AND task wakes
/// from firing mid-call). So a nested call to a tool that declares a
/// `timeout` parameter gets one derived from the script's `timeout_ms` when
/// the script did not set it: the call stays bounded even where the deadline
/// preemption does not. Never overrides a caller-specified timeout; with no
/// script deadline there is nothing to honor — the call stays unbounded.
///
/// The injection carries a margin above the script deadline: the script
/// deadline's own signal settles the call at `timeout_ms` (the deadline
/// branch of the dispatch race), and the injected tool timeout must fire
/// AFTER that signal — both landing at ~`timeout_ms` would race, and the
/// tool's timeout could win (the call settling with the tool's message
/// instead of the script's). The margin only delays the orphan child's kill.
const INJECTED_TIMEOUT_MARGIN_SECS: f64 = 0.5;

fn inject_default_timeout(input: &mut Value, declares_timeout: bool, timeout_ms: Option<i64>) {
    let Some(ms) = timeout_ms else { return };
    let Some(obj) = input.as_object_mut() else {
        return;
    };
    if !declares_timeout || obj.contains_key("timeout") {
        return;
    }
    // Seconds, per the tool's parameter: the floor is 1 s (0/negative is
    // invalid input to the tool), the cap its maximum (a larger injection
    // would be rejected as an invalid timeout).
    let secs =
        ((ms as f64) / 1000.0 + INJECTED_TIMEOUT_MARGIN_SECS).clamp(1.0, INJECTED_TIMEOUT_MAX_SECS);
    obj.insert("timeout".into(), json!(secs));
}

/// Upstream `toScriptValue`: a tool that declares an `outputSchema` resolves
/// its structured content — also for error results that carry one; any other
/// tool resolves its text; a failure rejects with the tool's error text.
///
/// pi-rust (WP-802): the bash structured content is stored in the result
/// `details` (the upstream `structuredContent` keys plus the pi truncation
/// keys), so a declared tool whose result carries no top-level
/// `structuredContent` resolves its `details` — when they hold at least one
/// field its `outputSchema` declares (the bash timeout details carry only the
/// pi truncation keys; those stay an error result, like upstream).
fn tool_result_to_script(
    name: &str,
    trm: &Value,
    output_schema: Option<&Value>,
) -> (bool, Option<String>) {
    if output_schema.is_some() {
        if let Some(sc) = trm.get("structuredContent").filter(|v| !v.is_null()) {
            return (true, Some(sc.to_string()));
        }
        if let Some(det) = trm
            .get("details")
            .filter(|d| details_are_structured(d, output_schema))
        {
            return (true, Some(det.to_string()));
        }
    }
    let text = text_of_content(trm.get("content"));
    let is_error = trm.get("isError").and_then(Value::as_bool).unwrap_or(false);
    if is_error {
        let msg = if text.trim().is_empty() {
            format!("Tool \"{name}\" failed")
        } else {
            text
        };
        (false, Some(msg))
    } else {
        (
            true,
            Some(serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into())),
        )
    }
}

fn text_of_content(content: Option<&Value>) -> String {
    content
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// The result `details` stand in for the tool's `structuredContent` (WP-802):
/// a non-empty object holding at least one field the `outputSchema` declares.
fn details_are_structured(details: &Value, output_schema: Option<&Value>) -> bool {
    let Some(props) = output_schema
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    details
        .as_object()
        .is_some_and(|o| !o.is_empty() && o.keys().any(|k| props.contains_key(k)))
}

// ---------------------------------------------------------------------------
// models.* (catalog access; classify/generateImages are typed E5S11 errors)
// ---------------------------------------------------------------------------

fn models_call(ctx: &Core, call: &HostCall) -> (bool, Option<String>) {
    let args: Vec<Value> = call
        .args
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    match call.name.as_str() {
        "models.getModelsOfType" | "models.getAvailableOfType" => {
            let mtype = match model_type(args.first()) {
                Ok(t) => t,
                Err(e) => return (false, Some(e)),
            };
            let provider = args.get(1).and_then(Value::as_str);
            let models = registry_models(ctx, mtype, provider);
            (
                true,
                Some(serde_json::to_string(&models).unwrap_or_else(|_| "[]".into())),
            )
        }
        "models.getModelOfType" => {
            let mtype = match model_type(args.first()) {
                Ok(t) => t,
                Err(e) => return (false, Some(e)),
            };
            let (Some(provider), Some(id)) = (
                args.get(1).and_then(Value::as_str),
                args.get(2).and_then(Value::as_str),
            ) else {
                return (
                    false,
                    Some(format!(
                        "models.getModelOfType(type, provider, id) expects three strings, got ({}). The provider and the id are separate arguments, for example models.getModelOfType(\"classifier\", \"typesafe\", \"jev-latest\").",
                        args.iter().map(describe_value).collect::<Vec<_>>().join(", ")
                    )),
                );
            };
            match ctx.registry().resolve(provider, id) {
                Some(m) if m.model_type.as_deref() == Some(mtype) => (
                    true,
                    Some(serde_json::to_string(&model_info(m)).unwrap_or_else(|_| "null".into())),
                ),
                Some(m) => {
                    let actual = m.model_type.as_deref().unwrap_or("chat");
                    (
                        false,
                        Some(format!(
                            "\"{provider}/{id}\" is {actual} model, not {mtype} model. List the {mtype} models you can use with models.getAvailableOfType(\"{mtype}\")."
                        )),
                    )
                }
                // Upstream: undefined for an unknown provider or id.
                None => (true, None),
            }
        }
        "models.classify" => (false, Some(E5S11_CLASSIFY.into())),
        "models.generateImages" => (false, Some(E5S11_IMAGES.into())),
        other => (false, Some(format!("Unknown global \"{other}\""))),
    }
}

/// Upstream `toModelType`: "chat", "image", or "classifier".
fn model_type(v: Option<&Value>) -> Result<&'static str, String> {
    let bad = || {
        format!(
            "Unknown model type {}. Use \"chat\", \"image\", or \"classifier\".",
            v.map(json_value_text).unwrap_or_else(|| "undefined".into())
        )
    };
    match v.and_then(Value::as_str) {
        Some("chat") => Ok("chat"),
        Some("image") => Ok("image"),
        Some("classifier") => Ok("classifier"),
        _ => Err(bad()),
    }
}

/// A script value in an error message (upstream `describeValue`): `undefined`,
/// `a string`, `an array`, or its keys.
fn describe_value(v: &Value) -> String {
    if v.is_null() {
        return "null".into();
    }
    if v.is_array() {
        return if v.as_array().is_some_and(Vec::is_empty) {
            "an empty array".into()
        } else {
            "an array".into()
        };
    }
    if let Some(obj) = v.as_object() {
        if obj.is_empty() {
            return "{}".into();
        }
        let keys: Vec<&str> = obj.keys().take(6).map(|k| k.as_str()).collect();
        return format!("{{ {} }}", keys.join(", "));
    }
    if v.is_string() {
        "a string".into()
    } else if v.is_number() {
        "a number".into()
    } else if v.is_boolean() {
        "a boolean".into()
    } else {
        "a value".into()
    }
}

fn json_value_text(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "undefined".into())
}

fn registry_models(ctx: &Core, mtype: &str, provider: Option<&str>) -> Vec<Value> {
    ctx.registry()
        .all_models()
        .filter(|m| m.model_type.as_deref() == Some(mtype))
        .filter(|m| provider.is_none_or(|p| m.provider == p))
        .map(model_info)
        .collect()
}

/// The catalog entry a script sees (upstream `toModelInfo` — the model without
/// credentials; the core's `Model` carries no headers).
fn model_info(m: &crate::registry::Model) -> Value {
    json!({
        "id": m.id,
        "name": m.name,
        "provider": m.provider,
        "api": m.api,
        "type": m.model_type,
        "reasoning": m.reasoning,
        "input": m.input,
        "contextWindow": m.context_window,
        "maxTokens": m.max_tokens,
    })
}

// ---------------------------------------------------------------------------
// store() / load() — `codemode-store` session entries
// ---------------------------------------------------------------------------

/// Upstream `readCodemodeStore`: the `codemode-store` entries on the branch,
/// applied from the root (deletes and sets in entry order).
fn read_store(ctx: &Core) -> Map<String, Value> {
    let mut store: Map<String, Value> = Map::new();
    for entry in ctx.session.entries() {
        if entry.get("type").and_then(Value::as_str) != Some("custom")
            || entry.get("customType").and_then(Value::as_str) != Some(CODEMODE_STORE_ENTRY_TYPE)
        {
            continue;
        }
        let Some(data) = entry.get("data") else {
            continue;
        };
        if let Some(del) = data.get("delete").and_then(Value::as_array) {
            for k in del.iter().filter_map(Value::as_str) {
                store.remove(k);
            }
        }
        if let Some(set) = data.get("set").and_then(Value::as_object) {
            for (k, v) in set {
                store.insert(k.clone(), v.clone());
            }
        }
    }
    store
}

/// The `load()` snapshot: `{ key: jsonText }` (the prelude parses each value).
fn load_store(ctx: &Core) -> Value {
    let mut out = Map::new();
    for (k, v) in read_store(ctx) {
        if let Ok(text) = serde_json::to_string(&v) {
            out.insert(k, Value::String(text));
        }
    }
    Value::Object(out)
}

/// Upstream: a successful script's writes become one `codemode-store` entry
/// (`{ set: {key: value}, delete: [keys] }`). `writes_json` is the prelude's
/// `[[key, jsonText], ...]` / `[[key], ...]` array.
fn save_store(ctx: &Core, writes_json: &str) {
    let Ok(entries) = serde_json::from_str::<Vec<Value>>(writes_json) else {
        return;
    };
    let mut set = Map::new();
    let mut delete = Vec::new();
    for e in entries {
        let Some(arr) = e.as_array() else { continue };
        let Some(key) = arr.first().and_then(Value::as_str) else {
            continue;
        };
        if arr.len() >= 2 {
            if let Some(vj) = arr[1].as_str() {
                if let Ok(v) = serde_json::from_str::<Value>(vj) {
                    set.insert(key.to_string(), v);
                }
            }
        } else {
            delete.push(json!(key));
        }
    }
    if !set.is_empty() || !delete.is_empty() {
        ctx.session.append_entry(json!({
            "customType": CODEMODE_STORE_ENTRY_TYPE,
            "data": { "set": Value::Object(set), "delete": delete },
        }));
    }
}

// ---------------------------------------------------------------------------
// Result formatting (upstream formatOutput / joinAdjacentText / truncateOutput
// / saveImages / the header)
// ---------------------------------------------------------------------------

fn text_block(text: String) -> Value {
    json!({"type": "text", "text": text})
}

fn format_result(
    _ctx: &Core,
    outcome: &ScriptOutcome,
    tool_call_id: &str,
    started: Instant,
    max_output_tokens: Option<i64>,
    timeout_ms: Option<i64>,
    timed_out: bool,
) -> ExecResult {
    let wall = started.elapsed().as_secs_f64();
    // The script output, then (upstream: a returned value is appended like
    // text()).
    let mut script_output: Vec<OutputItem> = outcome.output.clone();
    if outcome.ok {
        if let Some(v) = outcome.value.as_deref() {
            script_output.push(OutputItem::Text {
                text: value_text(v),
                console: false,
            });
        }
    }
    let mut items = format_output(&script_output);
    if !outcome.ok {
        items.push(text_block(format!(
            "Script error:\n{}",
            format_error(outcome, timed_out, timeout_ms)
        )));
    }
    let (items, full_output_path) = truncate_output(
        join_adjacent_text(items),
        max_output_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
    );
    // After truncation (which joins the text and moves images after them), save
    // each image to a temp file with its label before it.
    let items = join_adjacent_text(save_images(items));
    let header = format!(
        "{}\nWall time {:.1} seconds\nOutput:\n",
        if outcome.ok {
            "Script completed"
        } else {
            "Script failed"
        },
        wall
    );
    let mut content = vec![text_block(header)];
    content.extend(items);
    let mut details = json!({"calls": call_records_json(outcome, tool_call_id)});
    if let Some(path) = full_output_path {
        details["fullOutputPath"] = json!(path);
    }
    ExecResult {
        content: Value::Array(content),
        details,
        is_error: !outcome.ok,
        terminate: false,
    }
}

/// Upstream `valueText`: a string return is the string; anything else is its
/// compact JSON. `json_text` is the JSON of the returned value.
fn value_text(json_text: &str) -> String {
    match serde_json::from_str::<Value>(json_text) {
        Ok(Value::String(s)) => s,
        Ok(v) => v.to_string(),
        Err(_) => json_text.to_string(),
    }
}

/// Upstream `formatOutput`: the `==> text N/M <==` headers for several text
/// items; the `console.*` lines follow in one `<console_output>` block.
fn format_output(output: &[OutputItem]) -> Vec<Value> {
    let total = output
        .iter()
        .filter(|i| matches!(i, OutputItem::Text { console: false, .. }))
        .count();
    let mut items: Vec<Value> = Vec::new();
    let mut console_lines: Vec<String> = Vec::new();
    let mut index = 0;
    for item in output {
        match item {
            OutputItem::Image { data, mime } => {
                items.push(json!({"type": "image", "data": data, "mimeType": mime}));
            }
            OutputItem::Text {
                text,
                console: true,
            } => console_lines.push(text.clone()),
            OutputItem::Text {
                text,
                console: false,
            } => {
                index += 1;
                let text = if total > 1 {
                    format!("==> text {index}/{total} <==\n{text}")
                } else {
                    text.clone()
                };
                items.push(text_block(text));
            }
        }
    }
    if !console_lines.is_empty() {
        items.push(text_block(format!(
            "<console_output>\n{}\n</console_output>",
            console_lines.join("\n")
        )));
    }
    items
}

/// Upstream `joinAdjacentText`: adjacent text items join into one, each part
/// starting on its own line (a `\n` between parts whose predecessor did not end
/// in one).
fn join_adjacent_text(items: Vec<Value>) -> Vec<Value> {
    let mut joined: Vec<Value> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let mut last_part = String::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("text") {
            if !parts.is_empty() {
                joined.push(text_block(parts.concat()));
                parts.clear();
            }
            last_part = String::new();
            joined.push(item);
            continue;
        }
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !last_part.is_empty() && !last_part.ends_with('\n') {
            parts.push("\n".to_string());
            last_part = "\n".to_string();
        }
        parts.push(text.clone());
        if !text.is_empty() {
            last_part = text;
        }
    }
    if !parts.is_empty() {
        joined.push(text_block(parts.concat()));
    }
    joined
}

/// Upstream `truncateOutput`: over the token budget, the text becomes one item
/// keeping the head and tail; the full text spills to a temp file. Returns the
/// items and (when truncated and spilled) the full-output path.
fn truncate_output(items: Vec<Value>, max_tokens: i64) -> (Vec<Value>, Option<String>) {
    let texts: Vec<String> = items
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|i| i.get("text").and_then(Value::as_str).map(str::to_string))
        .collect();
    let combined = texts.join("\n");
    let budget = (max_tokens * CHARS_PER_TOKEN).max(0) as usize;
    if texts.is_empty() || combined.chars().count() <= budget {
        return (items, None);
    }
    let head_chars = budget / 2;
    let tail_chars = budget - head_chars;
    let total_chars = combined.chars().count();
    let removed = total_chars - head_chars - tail_chars;
    let head: String = combined.chars().take(head_chars).collect();
    let tail: String = combined.chars().skip(total_chars - tail_chars).collect();
    let lines = combined.lines().count();
    let mut text = format!(
        "Warning: truncated output (original token count: {})\nTotal output lines: {}\n\n{}…{} tokens truncated…{}",
        total_chars.div_ceil(CHARS_PER_TOKEN as usize),
        lines,
        head,
        removed.div_ceil(CHARS_PER_TOKEN as usize),
        tail
    );
    let path = std::env::temp_dir().join(format!("pi-codemode-{}.txt", uuid::Uuid::new_v4()));
    let mut spilled = None;
    match std::fs::write(&path, &combined) {
        Ok(_) => {
            text += &format!(
                "\n\n[Full output: {} (read with offset/limit)]",
                path.display()
            );
            spilled = Some(path.to_string_lossy().into_owned());
        }
        Err(e) => {
            text += &format!("\n\n[Could not save the full output: {e}]");
        }
    }
    let images: Vec<Value> = items
        .into_iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("image"))
        .collect();
    let mut out = vec![text_block(text)];
    out.extend(images);
    (out, spilled)
}

/// Upstream `saveImages`: each image is saved to a temp file with a text label
/// before it (the model sees the image but has no other way to reach its
/// bytes). Images shown more than once are saved once.
fn save_images(items: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut labels: HashMap<String, String> = HashMap::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) == Some("image") {
            let data = item
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mime = item
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let label = labels
                .entry(data.clone())
                .or_insert_with(|| save_image(&data, &mime))
                .clone();
            out.push(text_block(label));
            out.push(item);
        } else {
            out.push(item);
        }
    }
    out
}

fn save_image(data_b64: &str, mime: &str) -> String {
    let bytes = crate::tools::b64_decode(data_b64);
    let size = format_size(bytes.len());
    let ext = match mime {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => {
            return format!(
            "[Image ({mime}, {size}) could not be saved: no file extension for image type {mime}]"
        )
        }
    };
    let path = std::env::temp_dir().join(format!("pi-codemode-{}{}", uuid::Uuid::new_v4(), ext));
    match std::fs::write(&path, &bytes) {
        Ok(_) => format!("[Image saved to {} ({mime}, {size})]", path.display()),
        Err(e) => format!("[Image ({mime}, {size}) could not be saved: {e}]"),
    }
}

/// Upstream `formatSize` (a compact human byte size).
fn format_size(bytes: usize) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Upstream `formatError` + `formatCallSummary`.
fn format_error(outcome: &ScriptOutcome, timed_out: bool, timeout_ms: Option<i64>) -> String {
    let head = match outcome.kind {
        OutcomeKind::Script => match &outcome.error {
            Some(e) => e.stack.clone().unwrap_or_else(|| {
                format!("{}: {}", e.name.as_deref().unwrap_or("Error"), e.message)
            }),
            None => "Error: the script failed".into(),
        },
        OutcomeKind::Interrupted => {
            if timed_out {
                format!(
                    "Script timed out: Execution timed out after {} ms",
                    timeout_ms.unwrap_or(0)
                )
            } else {
                "Script aborted: Execution aborted".into()
            }
        }
        OutcomeKind::Sandbox => format!(
            "Script sandbox failed: {}",
            outcome
                .error
                .as_ref()
                .map(|e| e.message.clone())
                .unwrap_or_default()
        ),
    };
    format!("{head}\n\n{}", format_call_summary(&outcome.calls))
}

fn format_call_summary(calls: &[sandbox::CallRecord]) -> String {
    if calls.is_empty() {
        return "No tool calls were made.".into();
    }
    let list: Vec<String> = calls
        .iter()
        .map(|c| format!("{} ({})", c.name, status_str(c.status)))
        .collect();
    format!(
        "Tool calls made before the failure (they are not undone): {}",
        list.join(", ")
    )
}

fn status_str(s: CallStatus) -> &'static str {
    match s {
        CallStatus::Ok => "ok",
        CallStatus::Error => "error",
        CallStatus::Cancelled => "cancelled",
    }
}

/// The nested call rows for the details (the renderer shows them; the model
/// never sees them as tool calls). The id is `<codemode call id>/<n>`.
fn call_records_json(outcome: &ScriptOutcome, tool_call_id: &str) -> Value {
    Value::Array(
        outcome
            .calls
            .iter()
            .map(|c| {
                json!({
                    "id": format!("{tool_call_id}/{}", c.id),
                    "name": c.name,
                    "args": c.args,
                    "status": status_str(c.status),
                    "durationMs": c.duration_ms,
                    "error": c.error,
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The upstream `bashOutputSchema` shape (bash.ts).
    fn bash_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "output": {"type": "string"},
                "truncated": {"type": "boolean"},
                "full_output_path": {"type": "string"},
                "exit_code": {"type": "number"},
                "wall_time_seconds": {"type": "number"}
            },
            "required": ["output", "truncated", "exit_code", "wall_time_seconds"]
        })
    }

    #[test]
    fn declared_tool_resolves_structured_content() {
        // Upstream `toScriptValue`: structuredContent first — also on errors.
        let schema = bash_schema();
        let trm = json!({
            "content": [{"type": "text", "text": "hi"}],
            "structuredContent": {"output": "hi\n", "exit_code": 0},
            "isError": false
        });
        let (ok, payload) = tool_result_to_script("bash", &trm, Some(&schema));
        assert!(ok);
        let v: Value = serde_json::from_str(payload.as_deref().unwrap()).unwrap();
        assert_eq!(v["output"], json!("hi\n"));
        assert_eq!(v["exit_code"], json!(0));
        // An error result that carries structuredContent still resolves.
        let trm_err = json!({
            "content": [{"type": "text", "text": "boom"}],
            "structuredContent": {"output": "x", "exit_code": 1},
            "isError": true
        });
        let (ok, payload) = tool_result_to_script("bash", &trm_err, Some(&schema));
        assert!(ok);
        let v: Value = serde_json::from_str(payload.as_deref().unwrap()).unwrap();
        assert_eq!(v["output"], json!("x"));
        assert_eq!(v["exit_code"], json!(1));
    }

    #[test]
    fn declared_tool_resolves_details_when_no_structured_content() {
        // pi-rust (WP-802): the bash structured content lives in `details`.
        let schema = bash_schema();
        let trm = json!({
            "content": [{"type": "text", "text": "hi\n"}],
            "details": {"output": "hi\n", "truncated": false, "exit_code": 0, "wall_time_seconds": 0.0},
            "isError": false
        });
        let (ok, payload) = tool_result_to_script("bash", &trm, Some(&schema));
        assert!(ok);
        let v: Value = serde_json::from_str(payload.as_deref().unwrap()).unwrap();
        assert_eq!(v["output"], json!("hi\n"));
        assert_eq!(v["truncated"], json!(false));
        assert_eq!(v["exit_code"], json!(0));
        assert!(v["wall_time_seconds"].is_f64());
        // A non-zero exit (an error result for the model) still resolves.
        let trm_err = json!({
            "content": [{"type": "text", "text": "x\n\nCommand exited with code 1"}],
            "details": {"output": "x", "truncated": false, "exit_code": 1, "wall_time_seconds": 0.0},
            "isError": true
        });
        let (ok, payload) = tool_result_to_script("bash", &trm_err, Some(&schema));
        assert!(ok);
        let v: Value = serde_json::from_str(payload.as_deref().unwrap()).unwrap();
        assert_eq!(v["exit_code"], json!(1));
    }

    #[test]
    fn undeclared_tool_ignores_structured_content() {
        // The gate (upstream `tool.outputSchema &&`): without the declaration
        // the result is the text, structuredContent or not.
        let trm = json!({
            "content": [{"type": "text", "text": "hi"}],
            "structuredContent": {"output": "hi\n"}
        });
        let (ok, payload) = tool_result_to_script("read", &trm, None);
        assert!(ok);
        assert_eq!(payload.as_deref(), Some(r#""hi""#));
        // An undeclared tool's error rejects with its text.
        let trm_err = json!({"content": [{"type": "text", "text": "boom"}], "isError": true});
        let (ok, payload) = tool_result_to_script("read", &trm_err, None);
        assert!(!ok);
        assert_eq!(payload.as_deref(), Some("boom"));
    }

    #[test]
    fn details_without_schema_fields_stay_an_error() {
        // The bash timeout: the details carry only the pi truncation keys
        // (no `outputSchema` field) — upstream has no structuredContent and
        // rejects, so the bridge rejects too.
        let schema = bash_schema();
        let trm = json!({
            "content": [{"type": "text", "text": "out\n\nCommand timed out after 5 seconds"}],
            "details": {"truncation": {"totalLines": 1}, "fullOutputPath": "/tmp/x.txt"},
            "isError": true
        });
        let (ok, payload) = tool_result_to_script("bash", &trm, Some(&schema));
        assert!(!ok);
        assert!(payload.unwrap().contains("timed out"));
    }

    // -----------------------------------------------------------------------
    // Bug round 1 (WP9 review)
    // -----------------------------------------------------------------------

    /// Bug 1 (WP9 review): dropping the host end of a run — the cancel shape,
    /// the host future is dropped mid-run — cuts the VM through the
    /// StopOnDrop guard: the driver thread ends with an `Interrupted`
    /// outcome instead of leaking and spinning forever. Before the fix nothing
    /// raised `stop` off-deadline, and a pure `while(true){}` never touches
    /// the channels, so dropping them changed nothing.
    ///
    /// The two bug-1 tests serialize on `BUG1_LOCK`: the cancel test below
    /// finds THE thread spinning at ~100% CPU in the process, and this test's
    /// driver is another (bounded) infinite spinner — running them together
    /// could cross-target.
    #[test]
    fn dropping_the_host_end_cuts_a_runaway_vm() {
        let _lock = BUG1_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stop = Arc::new(AtomicBool::new(false));
        let (req_tx, req_rx) = tokio::sync::mpsc::unbounded_channel::<DriverMsg>();
        let (res_tx, res_rx) = mpsc::channel::<HostSettle>();
        let (out_tx, out_rx) = mpsc::channel::<ScriptOutcome>();
        let stop_drv = stop.clone();
        std::thread::spawn(move || {
            let outcome = sandbox::run_driver(
                ScriptSpec {
                    code: "while(true){}".into(),
                    tools: Vec::new(),
                    globals: Vec::new(),
                    store: json!({}),
                },
                stop_drv,
                req_tx,
                res_rx,
            );
            let _ = out_tx.send(outcome);
        });
        // The run starts (the VM spins in `while(true){}`). Give it a moment
        // to get there — a real cancel drops the host end of a RUNNING run
        // (dropping during the prelude eval would cut the VM before the
        // script starts, an engine-level failure nobody observes).
        std::thread::sleep(Duration::from_millis(500));
        // The host end of the future — the guard, the flag clone, the settle
        // sender, the call receiver — drops: the cancel shape. The guard
        // raises the flag; the VM's interrupt handler trips and the driver
        // thread ends.
        let guard = StopOnDrop(stop.clone());
        drop(res_tx);
        drop(req_rx);
        drop(stop);
        drop(guard); // the cut point (the fix)
        let outcome = out_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the VM was not cut — the driver thread leaked (no timeout_ms was set)");
        assert_eq!(outcome.kind, OutcomeKind::Interrupted);
    }

    /// Bug 1 tests serialize (see `dropping_the_host_end_cuts_a_runaway_vm`).
    static BUG1_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Linux: the process's thread ids (/proc/self/task entries).
    #[cfg(target_os = "linux")]
    fn thread_ids() -> Vec<u32> {
        std::fs::read_dir("/proc/self/task")
            .expect("read /proc/self/task")
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                e.file_name()
                    .into_string()
                    .ok()
                    .and_then(|s| s.parse().ok())
            })
            .collect()
    }

    /// Linux: one thread's cumulative CPU time in milliseconds
    /// (/proc/self/task/<tid>/stat utime+stime; USER_HZ is 100 on Linux).
    #[cfg(target_os = "linux")]
    fn thread_cpu_millis(tid: u32) -> Option<u64> {
        let stat = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")).ok()?;
        let rest = stat.rsplit_once(')')?.1;
        let f: Vec<&str> = rest.split_whitespace().collect();
        // f[0] = state (field 3); utime = field 14 -> f[11], stime = field 15 -> f[12].
        let utime: u64 = f.get(11)?.parse().ok()?;
        let stime: u64 = f.get(12)?.parse().ok()?;
        Some((utime + stime) * 10)
    }

    /// Bug 1 (WP9 review) through the real `execute()`: a runaway script with
    /// NO `timeout_ms` is cut when the host future is cancelled (dropped —
    /// the TUI-cancel shape). The leak is observed thread-specifically: the
    /// driver thread is the one burning ~100% CPU (the spinning script); after
    /// the cancel that exact thread must be gone within a bounded wait. Before
    /// the fix nothing raised `stop` off-deadline and the spun thread leaked
    /// forever (the reviewer's hand-repro ran past a 25 s kill with 19.5 s
    /// user CPU). Linux-only: the observation is /proc-based.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    // Safe across the awaits below: the lock holder is another test's harness
    // thread (never a task on THIS runtime), and this body blocks on `lock()`
    // before spawning anything — no task can deadlock on it.
    #[allow(clippy::await_holding_lock)]
    async fn runaway_script_without_timeout_is_cut_when_the_future_is_cancelled() {
        let _lock = BUG1_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (ctx, dir) = crate::agent::wp1216_session_reset_tests::minimal_core();
        let before: std::collections::HashSet<u32> = thread_ids().into_iter().collect();
        let ctx2 = ctx.clone();
        let h = tokio::spawn(async move {
            let _ = execute(&ctx2, "cm-cancel", &json!({"code": "while(true){}"})).await;
        });
        // The runaway script must be spinning: find THE thread burning CPU
        // that did not exist before the run started (the driver thread). The
        // VM takes a moment to start — bounded retry (200 ms CPU windows).
        let mut prev: Option<std::collections::HashMap<u32, u64>> = None;
        let mut spinner: Option<u32> = None;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let snap: std::collections::HashMap<u32, u64> = thread_ids()
                .into_iter()
                .filter_map(|t| thread_cpu_millis(t).map(|c| (t, c)))
                .collect();
            if let Some(p) = &prev {
                if let Some((t, _)) = snap.iter().find(|(t, c)| {
                    !before.contains(t) && c.saturating_sub(p.get(t).copied().unwrap_or(0)) >= 100
                }) {
                    spinner = Some(*t);
                    break;
                }
            }
            prev = Some(snap);
        }
        let spinner = spinner.expect(
            "no new thread started burning CPU — the codemode driver thread never spun the runaway script",
        );
        // Cancel: the host future is dropped mid-run.
        h.abort();
        // The await resolves once the runtime processed the drop (the future,
        // with its StopOnDrop guard, is gone).
        assert!(h.await.is_err(), "the cancelled task never finished");
        // The VM must be cut: the driver thread (the spinner) ends within a
        // bounded wait. Before the fix it never does (5 s of polling never
        // sees the tid go).
        let mut gone = false;
        for _ in 0..50 {
            if !thread_ids().contains(&spinner) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            gone,
            "the driver thread (tid {spinner}) leaked after the run was cancelled — the runaway VM was not cut"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Bug round 2 (Windows): the nested-call deadline must fire even when
    /// the dispatch never yields. Root cause: `timeout_at` polls the inner
    /// future FIRST (tokio time/timeout.rs) and only registers the timer
    /// once the inner future returns Pending; on Windows the child-pipe I/O
    /// (tokio's `io::blocking` wrapper, process/windows.rs — vs the epoll
    /// pipes on Unix) does not hand control to the timer before the child
    /// completes, so the deadline was only noticed AFTER the call ran to
    /// completion (CI: the `sleep 8` nested call ran the full 8.33 s). The
    /// fix runs the dispatch on a blocking-pool thread through
    /// `Handle::block_on` and races the deadline — the race does not depend
    /// on the dispatch yielding. Round 3 (the Windows deep fix): the raced
    /// deadline is a std::thread + oneshot signal, NOT a tokio timer —
    /// Windows CI showed `sleep_until` does not fire during the child-pipe
    /// I/O even with the dispatch on a blocking thread; the channel's wake
    /// goes through the task scheduler (the waker) instead. A busy-waiting
    /// dispatch (blocks its thread, never Pending) stands in for the Windows
    /// one on ANY platform: the old shape runs to completion (the bug), the
    /// new shape settles at the deadline (the fix).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nested_deadline_fires_when_the_dispatch_never_yields() {
        // The OLD shape: `timeout` around a never-yielding inner future —
        // the deadline is NOT enforced while the inner future runs (the
        // Windows failure, reproduced here: the inner completes first).
        let started = Instant::now();
        let old = tokio::time::timeout(Duration::from_millis(100), async {
            std::thread::sleep(Duration::from_millis(600));
            "completed"
        })
        .await;
        assert!(
            matches!(old, Ok("completed")),
            "the old shape must run the inner future to completion: {old:?}"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(500),
            "the old shape waited for the inner future: {:?}",
            started.elapsed()
        );

        // The NEW shape (the fix): the dispatch never yields either — but
        // the deadline is a std::thread + oneshot channel, not a tokio
        // timer: the send wakes the parked task through its waker (the task
        // scheduler), independent of the timer driver, so the cut lands even
        // where tokio timers do not advance during the dispatch (the
        // Windows child-pipe I/O). The dispatch occupies a blocking-pool
        // thread, not a worker, so a worker stays free to poll the woken task.
        let started = Instant::now();
        let rt_handle = tokio::runtime::Handle::current();
        let mut worker = tokio::task::spawn_blocking(move || {
            rt_handle.block_on(async {
                std::thread::sleep(Duration::from_millis(600));
                "completed"
            })
        });
        let (dl_tx, mut dl_rx) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let _ = dl_tx.send(());
        });
        let settled = tokio::select! {
            biased;
            r = &mut worker => format!("dispatch:{r:?}"),
            _ = &mut dl_rx => "deadline".to_string(),
        };
        worker.abort();
        assert_eq!(
            settled, "deadline",
            "the deadline must cut the never-yielding dispatch"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the cut must happen at the deadline, not after the dispatch: {:?}",
            started.elapsed()
        );
    }

    /// Bug round 2 (Windows) — the product contract on the REAL code path:
    /// a nested tool call with `timeout_ms` set settles with a timeout error
    /// AT the deadline. RED on Windows pre-fix (the `sleep 3` ran to
    /// completion — the deadline was only noticed after, elapsed ~3 s);
    /// green post-fix (the cut lands at ~300 ms). On Linux it pins the
    /// deadline mechanism in-process (the e2e test covers it via the
    /// binary).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nested_call_settles_with_a_timeout_at_the_deadline() {
        let (ctx, dir) = crate::agent::wp1216_session_reset_tests::minimal_core();
        // The deadline race spawns its dispatch through the core's
        // self-reference (minimal_core leaves it unset — see there).
        let _ = ctx.self_weak.set(Arc::downgrade(&ctx));
        let code = "// @options: {\"timeout_ms\": 300}\nawait tools.bash({ command: \"sleep 3\" }); text(\"NOT-REACHED\");";
        let started = Instant::now();
        let r = execute(&ctx, "cm-deadline", &json!({"code": code})).await;
        let elapsed = started.elapsed();
        let text: String = r
            .content
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        assert!(
            text.contains("Script timed out: Execution timed out after 300 ms"),
            "{text}"
        );
        assert!(
            !text.contains("NOT-REACHED"),
            "the script continued after the deadline: {text}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "the nested call ran to completion: {elapsed:?} elapsed"
        );
        let calls = r
            .details
            .get("calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(
            calls[0].get("status").and_then(Value::as_str),
            Some("error")
        );
        let err = calls[0].get("error").and_then(Value::as_str).unwrap_or("");
        assert!(
            err.contains("timed out"),
            "the call settles with the timeout: {err}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// E5S17 follow-up (Windows mitigation): the injected default timeout
    /// for nested shell calls — a tool that declares `timeout` + a script
    /// deadline carries `timeout_ms / 1000 + margin` seconds; the bash tool
    /// enforces it with its OS-level watchdog (tools.rs `run_shell`), the
    /// mechanism that reliably fires on Windows.
    #[test]
    fn nested_shell_calls_carry_an_injected_default_timeout() {
        // The tool declares `timeout` + the script set a deadline → the
        // injected default (seconds, derived from timeout_ms + the race
        // margin — the tool timeout must fire AFTER the script deadline's
        // own signal, or it could win the dispatch race and the call would
        // settle with the tool's message instead of the script's).
        let mut input = json!({"command": "sleep 8"});
        inject_default_timeout(&mut input, true, Some(1500));
        assert_eq!(
            input["timeout"].as_f64(),
            Some(1.5 + INJECTED_TIMEOUT_MARGIN_SECS)
        );
        // The floor: 1 s (0/negative is invalid input to the tool).
        let mut input = json!({"command": "x"});
        inject_default_timeout(&mut input, true, Some(100));
        assert_eq!(input["timeout"].as_f64(), Some(1.0));
        // The cap: the tool's maximum — a larger injection would be rejected
        // as an invalid timeout.
        let mut input = json!({"command": "x"});
        inject_default_timeout(&mut input, true, Some(i64::MAX));
        assert_eq!(input["timeout"].as_f64(), Some(INJECTED_TIMEOUT_MAX_SECS));
        // A caller-specified timeout is never overridden.
        let mut input = json!({"command": "x", "timeout": 30});
        inject_default_timeout(&mut input, true, Some(1500));
        assert_eq!(input["timeout"].as_f64(), Some(30.0));
        // No script deadline → nothing to honor: no injection.
        let mut input = json!({"command": "x"});
        inject_default_timeout(&mut input, true, None);
        assert!(input.get("timeout").is_none());
        // A tool without a `timeout` parameter is unaffected.
        let mut input = json!({"path": "x"});
        inject_default_timeout(&mut input, false, Some(1500));
        assert!(input.get("timeout").is_none());
        // A non-object input (the pipeline rejects it later) is untouched.
        let mut input = json!("x");
        inject_default_timeout(&mut input, true, Some(1500));
        assert_eq!(input, json!("x"));
    }

    /// Bug 3 (WP9 review): codemode input over the cap is rejected at input
    /// validation with a clear typed error — before the fix the oversized
    /// `code` rode the `tool_call` decision line into the NDJSON bridge, whose
    /// 1 MB cap rejected it with an unmatched `{id: null}` response: a 30 s
    /// stall, a degraded bridge (extension tools lost), exit 3.
    #[tokio::test]
    async fn oversized_code_is_rejected_with_a_clear_error() {
        let (ctx, dir) = crate::agent::wp1216_session_reset_tests::minimal_core();
        let code = "x".repeat(MAX_CODE_BYTES + 4096);
        let r = execute(&ctx, "cm-big", &json!({"code": code})).await;
        assert!(r.is_error, "the oversized code must be an error result");
        let text = r
            .content
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        assert!(text.contains("codemode input too large"), "{text}");
        assert!(
            text.contains(&MAX_CODE_BYTES.to_string()),
            "the error names the cap: {text}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
