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
use std::collections::HashMap;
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
// Upstream `ARGS_PREVIEW_CHARS` / `ERROR_PREVIEW_CHARS` live in the sandbox
// (call records); the model-call cost is not tracked here — the classifier/
// image usage rides the result the script receives (upstream also adds it to
// the tool result; pi-rust v0 does not — docs/codemode.md).

// E5S11: `models.classify()` / `models.generateImages()` are live — the
// classifier question API (the typesafe-system-one wire) and the OpenRouter
// image-generation wire (see the E5S11 section below + docs/codemode.md).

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
                // dispatch before the sleep branch, so the past-deadline gate
                // must be explicit).
                let (ok, payload) = match deadline {
                    None => dispatch(ctx, tool_call_id, &call, &seq, &output_schemas).await,
                    Some(dl) => {
                        let dl_tokio = tokio::time::Instant::from_std(dl);
                        if tokio::time::Instant::now() >= dl_tokio {
                            stop.store(true, Ordering::SeqCst);
                            timed_out = true;
                            call_timeout_settle(timeout_ms)
                        } else {
                            // Bug round 2 (Windows): the dispatch runs on its
                            // OWN blocking-pool thread and the deadline races
                            // it — the cut must not depend on the dispatch
                            // future yielding. The old `timeout_at(dl,
                            // dispatch(..))` polls the inner future FIRST
                            // (tokio time/timeout.rs) and only registers the
                            // timer once it returns Pending; on Windows the
                            // child-pipe I/O (tokio's `io::blocking` wrapper,
                            // process/windows.rs — vs the epoll pipes on Unix)
                            // does not hand control to the timer before the
                            // child completes, so the deadline was never
                            // enforced during the call (CI: the `sleep 8`
                            // nested call ran the full 8.33 s, the timeout
                            // tripped only after). The race below settles at
                            // the deadline no matter what the dispatch does:
                            // the dispatch future is cyclic (execute →
                            // dispatch → execute_tool_call → run_tool →
                            // execute) and carries no `Send` bound, so it runs
                            // through `Handle::block_on` on a `spawn_blocking`
                            // thread — a blocking-pool thread is not a worker,
                            // so the host task always yields and the timer is
                            // pollable on ANY worker count. The orphaned
                            // dispatch (and its child) die with the process —
                            // the documented cancel semantics.
                            let rt_handle = tokio::runtime::Handle::current();
                            let weak = ctx.self_weak.clone();
                            let id = tool_call_id.to_string();
                            let schemas = Arc::clone(&output_schemas);
                            let seq2 = Arc::clone(&seq);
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
                                    dispatch(&ctx, &id, &call, &seq2, &schemas).await
                                })
                            });
                            let outcome = tokio::select! {
                                biased;
                                // Completion wins ties — the old `timeout_at`
                                // polled the inner future first, too.
                                r = &mut worker => match r {
                                    Ok(pair) => pair,
                                    Err(e) => panic!("codemode nested call failed: {e}"),
                                },
                                _ = tokio::time::sleep_until(dl_tokio) => {
                                    stop.store(true, Ordering::SeqCst);
                                    timed_out = true;
                                    call_timeout_settle(timeout_ms)
                                }
                            };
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
) -> (bool, Option<String>) {
    if call.target == "global" {
        return models_call(ctx, call).await;
    }
    // A nested tool call: the normal pipeline (upstream `ctx.executeTool`).
    let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
    let nested_id = format!("{tool_call_id}/{n}");
    // The prelude spreads a tool's single args object as the JSON payload.
    let input: Value = call
        .args
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    match execute_tool_call(ctx, &nested_id, &call.name, &input, false).await {
        Ok((trm, _)) => tool_result_to_script(&call.name, &trm, output_schemas.get(&call.name)),
        Err(msg) => (false, Some(msg)),
    }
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
// models.* (catalog access; classify/generateImages are the E5S11 wires)
// ---------------------------------------------------------------------------

async fn models_call(ctx: &Core, call: &HostCall) -> (bool, Option<String>) {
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
        "models.classify" => classify_call(ctx, &args).await,
        "models.generateImages" => images_call(ctx, &args).await,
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
        let keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        let (shown, rest) = keys.split_at(keys.len().min(6));
        // Upstream `describeValue`: past six keys the rest ride as ", ...".
        return format!(
            "{{ {}{} }}",
            shown.join(", "),
            if rest.is_empty() { "" } else { ", ..." }
        );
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
// models.classify() / models.generateImages() — E5S11
//
// The port of upstream `ModelRegistry.classify`/`generateImages` as the
// codemode seams (upstream `createModelGlobals`'s `runModelCall`):
// - the script's model resolves by `provider`+`id` ONLY from the effective
//   registry (the frozen catalog merged with models.json/plugin extras —
//   `ctx.modelRegistry`'s resolution); a script-supplied baseUrl never
//   receives the credentials.
// - validation mistakes (bad model/context) reject with the upstream
//    message shapes; provider/wire failures NEVER throw — they settle as the
//    result object with `stopReason: "error"` + `errorMessage` (upstream
//    `classifierErrorResult` / `imageErrorResult`).
// - wires: the classifier question API is the System One wire
//   (`typesafe-system-one` — the `typesafe` provider + the openrouter/
//   vercel-ai-gateway/opencode/github-copilot System One classifiers);
//   image generation is the `openrouter-images` wire (the catalog's only
//   image API). The other catalog classifier APIs
//   (`cloudflare-workers-ai-system-one`, `openai-decisions`) have no pi-rust
//   wire yet — a typed error result, never a stubbed answer.
// - auth: `resolve_api_key` (auth.json → env) per provider; base: the
//   catalog entry's `baseUrl` with the `{PROVIDER}_BASE_URL` env override
//   (the same e2e seam as the chat drivers).
// ---------------------------------------------------------------------------

/// The upstream `ClassifierContext` shape (the validation error's hint).
const CLASSIFIER_CONTEXT_SHAPE: &str = "{ state: { ... }, images?: [{ type: \"image\", data: <base64>, mimeType }], questions: { <id>: { type: \"choice\", instructions, criteria: { <label>: <meaning> } } | { type: \"score\", instructions, criteria: [<lowest level>, ..., <highest level>] } | { type: \"bool\", instructions, criteria: { true: <meaning>, false: <meaning> } } } }";

/// The upstream `ImagesContext` shape (the validation error's hint).
const IMAGES_CONTEXT_SHAPE: &str = "{ input: [{ type: \"text\", text: <prompt> }, ...optional { type: \"image\", data: <base64>, mimeType } references] }";

/// Upstream `withArticle`: the "a"/"an" before a model type.
fn with_article(word: &str) -> &'static str {
    if matches!(
        word.as_bytes().first(),
        Some(b'a') | Some(b'e') | Some(b'i') | Some(b'o') | Some(b'u')
    ) {
        "an"
    } else {
        "a"
    }
}

/// Upstream `runModelCall` resolution: the script's model by `provider`+`id`
/// only, typed to the expected role. `Err` is the reject message (a
/// validation mistake — the script's argument, never a provider failure).
fn resolve_model_call<'a>(
    registry: &'a crate::registry::ModelRegistry,
    args: &[Value],
    name: &str,
    mtype: &str,
) -> Result<&'a crate::registry::Model, String> {
    let article = with_article(mtype);
    let list_hint =
        format!("List the {mtype} models you can use with models.getAvailableOfType(\"{mtype}\").");
    let given = args.first();
    let (provider, id) = match given {
        Some(v) if v.is_object() => (
            v.get("provider").and_then(Value::as_str),
            v.get("id").and_then(Value::as_str),
        ),
        _ => (None, None),
    };
    let (Some(provider), Some(id)) = (provider, id) else {
        // Upstream `describeValue`: a missing argument reads "undefined",
        // an explicit null reads "null" (a spread `undefined` crosses the
        // sandbox as a JSON array and arrives as null — upstream too).
        let undefined_hint = if given.is_none_or(|v| v.is_null()) {
            " models.getModelOfType() returns undefined for an unknown provider or id."
        } else {
            ""
        };
        let described = match given {
            None => "undefined".to_string(),
            Some(v) => describe_value(v),
        };
        return Err(format!(
            "{name}() expects {article} {mtype} model as its first argument, got {described}.{undefined_hint} {list_hint}"
        ));
    };
    let resolved = match registry.resolve(provider, id) {
        Some(m) => m,
        None => {
            return Err(format!(
                "Unknown {mtype} model \"{provider}/{id}\". {list_hint}"
            ))
        }
    };
    let actual = resolved.model_type.as_deref().unwrap_or("chat");
    if actual != mtype {
        // Upstream `runModelCall`: the article rides on BOTH types.
        return Err(format!(
            "\"{provider}/{id}\" is {} {actual} model, not {} {mtype} model. {list_hint}",
            with_article(actual),
            article
        ));
    }
    Ok(resolved)
}

/// The endpoint a model call runs against: the catalog entry's `baseUrl`
/// with the `{PROVIDER}_BASE_URL` env override (the same seam as the chat
/// drivers — the e2e mock endpoints), and the provider's resolved API key.
fn model_endpoint(ctx: &Core, m: &crate::registry::Model) -> Result<(String, String), String> {
    let env_name = format!("{}_BASE_URL", m.provider).to_uppercase();
    let base = std::env::var(env_name.as_str())
        .ok()
        .filter(|b| !b.trim().is_empty())
        .or_else(|| {
            m.base_url
                .as_deref()
                .filter(|b| !b.trim().is_empty())
                .map(str::to_string)
        })
        .ok_or_else(|| {
            format!(
                "no base URL for {}/{} — the catalog entry carries none and {env_name} is not set",
                m.provider, m.id
            )
        })?;
    let key =
        crate::auth::resolve_api_key(&m.provider, &ctx.agent_dir).map_err(|e| e.to_string())?;
    Ok((base, key))
}

/// A provider/wire failure as the result object upstream settles with
/// (`stopReason: "error"` + `errorMessage` — classify/generateImages never
/// throw on provider errors).
fn model_call_error(m: &crate::registry::Model, message: String) -> (bool, Option<String>) {
    (
        true,
        Some(
            json!({
                "provider": m.provider,
                "model": m.id,
                "stopReason": "error",
                "errorMessage": message,
            })
            .to_string(),
        ),
    )
}

/// Upstream `parseClassifierUsage`: `{input_tokens, output_tokens}` priced
/// from the model catalog rates (per million tokens); a missing or malformed
/// usage leaves the result without one instead of failing it.
fn classifier_usage(raw: Option<&Value>, cost: &crate::registry::Cost) -> Option<Value> {
    let raw = raw?;
    if raw.get("input_tokens").is_none() && raw.get("output_tokens").is_none() {
        return None;
    }
    let token_count = |k: &str| {
        raw.get(k)
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .unwrap_or(0)
    };
    let input = token_count("input_tokens");
    let output = token_count("output_tokens");
    let total_cost = (cost.input * input as f64 + cost.output * output as f64) / 1_000_000.0;
    Some(json!({
        "input": input,
        "output": output,
        "totalTokens": input + output,
        "cost": {"total": total_cost},
    }))
}

/// Upstream `system-one-shared.ts` `wireRequest`: the public `bool` questions
/// map to the wire-level `noul` type; state + questions ride as they are.
fn system_one_wire_request(context: &Value) -> Value {
    let questions = context
        .get("questions")
        .and_then(Value::as_object)
        .map(|questions| {
            questions
                .iter()
                .map(|(id, question)| {
                    let question = if question.get("type").and_then(Value::as_str) == Some("bool") {
                        let mut question = question.clone();
                        question["type"] = json!("noul");
                        question
                    } else {
                        question.clone()
                    };
                    (id.clone(), question)
                })
                .collect::<Map<_, _>>()
        })
        .unwrap_or_default();
    json!({
        "state": context.get("state").cloned().unwrap_or(json!({})),
        "questions": questions,
    })
}

/// Upstream `system-one-shared.ts` `parseAnswers`: every asked question gets
/// a validated answer (choice → choice + probabilities + confidence, score →
/// score + confidence, bool ← the wire `noul` probability). A missing or
/// malformed answer is a provider failure (the error result).
fn parse_system_one_answers(
    questions: &Map<String, Value>,
    answers: &Value,
) -> Result<Value, String> {
    let answers_obj = answers
        .as_object()
        .ok_or_else(|| "System One API returned an unexpected response".to_string())?;
    let number = |label: &str, value: &Value, field: String| -> Result<f64, String> {
        value
            .as_f64()
            .ok_or_else(|| format!("{label} returned an invalid {field}"))
    };
    let mut out = Map::new();
    for (id, question) in questions {
        let answer = answers_obj
            .get(id)
            .and_then(Value::as_object)
            .ok_or_else(|| format!("System One API did not return an answer for {id}"))?;
        let qtype = question.get("type").and_then(Value::as_str).unwrap_or("");
        let atype = answer.get("type").and_then(Value::as_str).unwrap_or("");
        let parsed = match qtype {
            "choice" => {
                let probs_in = answer
                    .get("probabilities")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        format!("System One API returned invalid probabilities for {id}")
                    })?;
                let mut probabilities = Map::new();
                for (label, probability) in probs_in {
                    probabilities.insert(
                        label.clone(),
                        json!(number(
                            "System One API",
                            probability,
                            format!("probability for {id}.{label}")
                        )?),
                    );
                }
                json!({
                    "type": "choice",
                    "choice": answer.get("choice").and_then(Value::as_str).ok_or_else(|| format!("System One API did not return a choice answer for {id}"))?,
                    "probabilities": probabilities,
                    "confidence": number("System One API", answer.get("confidence").unwrap_or(&Value::Null), format!("confidence for {id}"))?,
                })
            }
            "score" => json!({
                "type": "score",
                "score": if atype != "score" { return Err(format!("System One API did not return a score answer for {id}")); } else { number("System One API", answer.get("score").unwrap_or(&Value::Null), format!("score for {id}"))? },
                "confidence": number("System One API", answer.get("confidence").unwrap_or(&Value::Null), format!("confidence for {id}"))?,
            }),
            _ => {
                // The wire's bool type is `noul` (the request maps bool → noul).
                if atype != "noul" {
                    return Err(format!(
                        "System One API did not return a bool answer for {id}"
                    ));
                }
                json!({
                    "type": "bool",
                    "probability": number("System One API", answer.get("noul").unwrap_or(&Value::Null), format!("probability for {id}"))?,
                })
            }
        };
        out.insert(id.clone(), parsed);
    }
    Ok(Value::Object(out))
}

/// `models.classify(model, context)` — the classifier question API on the
/// System One wire (upstream `ModelRegistry.classify` → the
/// `typesafe-system-one` transport). Validation mistakes reject; provider/
/// wire failures settle as the error result.
async fn classify_call(ctx: &Core, args: &[Value]) -> (bool, Option<String>) {
    let model = match resolve_model_call(ctx.registry(), args, "models.classify", "classifier") {
        Ok(m) => m,
        Err(e) => return (false, Some(e)),
    };
    let context = match check_classifier_context(args.get(1)) {
        Ok(c) => c,
        Err(e) => return (false, Some(e)),
    };
    // Image classification (the per-service `compat.imageInput` forms) is
    // not ported in v0 — a typed rejection, never a silently dropped image.
    if context
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|images| !images.is_empty())
    {
        return (
            false,
            Some(
                "models.classify() image input is not available in pi-rust yet: the classifier services take images in per-service request forms (compat.imageInput) that pi-rust has not ported. Classify the state without images."
                    .to_string(),
            ),
        );
    }
    if model.api != "typesafe-system-one" {
        return model_call_error(
            model,
            format!(
                "Provider {} does not support classification: wire API {:?} has no classifier driver in pi-rust yet (the System One wire serves the classifier models)",
                model.provider, model.api
            ),
        );
    }
    let (base, key) = match model_endpoint(ctx, model) {
        Ok(e) => e,
        Err(e) => return model_call_error(model, e),
    };
    let request = system_one_wire_request(context);
    // Upstream payload: `{model, ...request}` (the json! macro has no
    // spread — merge the wire request under the model id).
    let mut body = request;
    if let Value::Object(map) = &mut body {
        map.insert("model".to_string(), json!(model.id));
    }
    let v = match crate::provider::system_one::classify_post(
        &reqwest::Client::new(),
        &base,
        &key,
        &body,
        &ctx.wire_policy.0,
        &std::collections::BTreeMap::new(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return model_call_error(model, format!("System One API error: {e}")),
    };
    let answers = match parse_system_one_answers(
        context
            .get("questions")
            .and_then(Value::as_object)
            .unwrap_or(&Map::new()),
        v.get("answers").unwrap_or(&json!({})),
    ) {
        Ok(a) => a,
        Err(e) => return model_call_error(model, e),
    };
    let mut result = json!({
        "provider": model.provider,
        "model": model.id,
        "answers": answers,
        "stopReason": "stop",
    });
    if let Some(usage) = classifier_usage(v.get("usage"), &model.cost) {
        result["usage"] = usage;
    }
    (true, Some(result.to_string()))
}

/// Upstream `checkClassifierContext`: the script's classifier context, read
/// field by field, so mistakes fail with the expected shape instead of a
/// provider error.
fn check_classifier_context(context: Option<&Value>) -> Result<&Value, String> {
    let fail = |problem: String| {
        format!(
            "models.classify() {problem}. Expected context: {CLASSIFIER_CONTEXT_SHAPE}. See \"Classify\" in {}.",
            super::CODEMODE_DOCS_PATH
        )
    };
    let Some(context) = context.filter(|v| v.is_object() && !v.is_array()) else {
        return Err(fail(format!(
            "expects a context object as its second argument, got {}",
            describe_value(context.unwrap_or(&Value::Null))
        )));
    };
    let state_ok = context
        .get("state")
        .is_some_and(|v| v.is_object() && !v.is_array());
    if !state_ok {
        return Err(fail(format!(
            "context.state must be an object, got {}",
            describe_value(context.get("state").unwrap_or(&Value::Null))
        )));
    }
    if let Some(images) = context.get("images") {
        if !images.is_array() {
            return Err(fail(format!(
                "context.images must be an array, got {}",
                describe_value(images)
            )));
        }
        for (index, image) in images.as_array().unwrap().iter().enumerate() {
            let is_block = image.get("type").and_then(Value::as_str) == Some("image")
                && image.get("data").is_some_and(Value::is_string)
                && image.get("mimeType").is_some_and(Value::is_string);
            if !is_block {
                return Err(fail(format!(
                    "context.images[{index}] must be an image block, got {}",
                    describe_value(image)
                )));
            }
        }
    }
    let Some(questions) = context
        .get("questions")
        .filter(|v| v.is_object() && !v.is_array() && !v.as_object().unwrap().is_empty())
    else {
        return Err(fail(format!(
            "context.questions must map question IDs to questions, got {}",
            describe_value(context.get("questions").unwrap_or(&Value::Null))
        )));
    };
    let is_strings =
        |values: Vec<&Value>| !values.is_empty() && values.iter().all(|v| v.is_string());
    for (id, question) in questions.as_object().unwrap() {
        let at = format!("context.questions.{id}");
        let Some(question) = question.as_object().filter(|q| !q.is_empty()) else {
            return Err(fail(format!(
                "{at} must be a question object, got {}",
                describe_value(question)
            )));
        };
        if !question.get("instructions").is_some_and(Value::is_string) {
            return Err(fail(format!("{at}.instructions must be a string")));
        }
        let criteria = question.get("criteria");
        match question.get("type").and_then(Value::as_str) {
            Some("choice") => {
                let values: Vec<&Value> = criteria
                    .and_then(Value::as_object)
                    .map(|o| o.values().collect())
                    .unwrap_or_default();
                if criteria.is_none_or(|c| !c.is_object() || c.is_array()) || !is_strings(values) {
                    return Err(fail(format!(
                        "{at} is a \"choice\" question, so criteria must map each label to its meaning"
                    )));
                }
            }
            Some("score") => {
                let values: Vec<&Value> = criteria
                    .and_then(Value::as_array)
                    .map(|a| a.iter().collect())
                    .unwrap_or_default();
                if !criteria.is_some_and(Value::is_array) || !is_strings(values) {
                    return Err(fail(format!(
                        "{at} is a \"score\" question, so criteria must list the levels as strings, lowest first"
                    )));
                }
            }
            Some("bool") => {
                let labels = criteria.and_then(Value::as_object);
                let ok = labels.is_some_and(|o| {
                    o.get("true").is_some_and(Value::is_string)
                        && o.get("false").is_some_and(Value::is_string)
                });
                if !ok {
                    return Err(fail(format!(
                        "{at} is a \"bool\" question, so criteria must be {{ true: string, false: string }}"
                    )));
                }
            }
            _ => {
                // Upstream `JSON.stringify(type)`: a missing type reads
                // "undefined" (the JS undefined interpolates as such).
                let got = question
                    .get("type")
                    .map(json_value_text)
                    .unwrap_or_else(|| "undefined".into());
                return Err(fail(format!(
                    "{at}.type must be \"choice\", \"score\", or \"bool\", got {got}"
                )));
            }
        }
    }
    Ok(context)
}

/// Upstream `checkImagesContext`: the script's image context, so mistakes
/// such as `{ prompt }` fail with the expected shape.
fn check_images_context(context: Option<&Value>) -> Result<&Value, String> {
    let fail = |problem: String| {
        format!(
            "models.generateImages() {problem}. Expected context: {IMAGES_CONTEXT_SHAPE}. See \"Generate images\" in {}.",
            super::CODEMODE_DOCS_PATH
        )
    };
    let Some(context) = context.filter(|v| v.is_object() && !v.is_array()) else {
        return Err(fail(format!(
            "expects a context object as its second argument, got {}",
            describe_value(context.unwrap_or(&Value::Null))
        )));
    };
    let input = context.get("input").and_then(Value::as_array);
    // Upstream: the generic message only for the missing/empty/non-array
    // case (a missing input reads "undefined" — `describeValue(undefined)`);
    // a bad block is named per index (`context.input[1] must be ...`).
    let Some(input) = input.filter(|input| !input.is_empty()) else {
        return Err(fail(format!(
            "context.input must be a non-empty array of blocks, got {}",
            context
                .get("input")
                .map(describe_value)
                .unwrap_or_else(|| "undefined".into())
        )));
    };
    for (index, block) in input.iter().enumerate() {
        let ok = match block.get("type").and_then(Value::as_str) {
            Some("text") => block.get("text").is_some_and(Value::is_string),
            Some("image") => {
                block.get("data").is_some_and(Value::is_string)
                    && block.get("mimeType").is_some_and(Value::is_string)
            }
            _ => false,
        };
        if !ok {
            return Err(fail(format!(
                "context.input[{index}] must be a text or image block, got {}",
                describe_value(block)
            )));
        }
    }
    Ok(context)
}

/// `models.generateImages(model, context)` — image generation on the
/// OpenRouter images wire (upstream `ModelRegistry.generateImages` → the
/// `openrouter-images` API). The script receives the result's `output` blocks
/// (text + base64 image); show them with `image()`.
async fn images_call(ctx: &Core, args: &[Value]) -> (bool, Option<String>) {
    let model = match resolve_model_call(ctx.registry(), args, "models.generateImages", "image") {
        Ok(m) => m,
        Err(e) => return (false, Some(e)),
    };
    let context = match check_images_context(args.get(1)) {
        Ok(c) => c,
        Err(e) => return (false, Some(e)),
    };
    if model.api != "openrouter-images" {
        return model_call_error(
            model,
            format!(
                "Provider {} does not support image generation: wire API {:?} has no image-generation driver in pi-rust yet",
                model.provider, model.api
            ),
        );
    }
    let (base, key) = match model_endpoint(ctx, model) {
        Ok(e) => e,
        Err(e) => return model_call_error(model, e),
    };
    // The request content: the script's text/image blocks (upstream
    // `buildParams` — image blocks become `data:` URLs).
    let content: Vec<Value> = context
        .get("input")
        .and_then(Value::as_array)
        .map(|input| {
            input
                .iter()
                .map(|block| match block.get("type").and_then(Value::as_str) {
                    Some("image") => json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{};base64,{}", block.get("mimeType").and_then(Value::as_str).unwrap_or(""), block.get("data").and_then(Value::as_str).unwrap_or("")) },
                    }),
                    _ => json!({
                        "type": "text",
                        "text": block.get("text").and_then(Value::as_str).unwrap_or(""),
                    }),
                })
                .collect()
        })
        .unwrap_or_default();
    // The modalities from the catalog entry's output (upstream
    // `model.output.includes("text")`).
    let modalities = if model.output.iter().any(|o| o == "text") {
        vec!["image".to_string(), "text".to_string()]
    } else {
        vec!["image".to_string()]
    };
    let v = match crate::provider::images::generate_images_post(
        &base,
        &key,
        &model.id,
        &content,
        &modalities,
        &ctx.wire_policy.0,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return model_call_error(model, format!("OpenRouter images error: {e}")),
    };
    // Upstream: `choices[0].message` — the text content + the `images` data
    // URLs; a malformed completion is a provider failure.
    let message = v
        .pointer("/choices/0/message")
        .ok_or_else(|| "OpenRouter images returned an unexpected response".to_string());
    let message = match message {
        Ok(m) => m,
        Err(e) => return model_call_error(model, e),
    };
    let mut output: Vec<Value> = Vec::new();
    if let Some(text) = message
        .get("content")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    {
        output.push(json!({ "type": "text", "text": text }));
    }
    if let Some(images) = message.get("images").and_then(Value::as_array) {
        for image in images {
            let url = match image.get("image_url") {
                Some(Value::String(s)) => s.clone(),
                Some(o) => o
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                None => String::new(),
            };
            // Upstream: only `data:` URLs; the rest is skipped.
            let Some((mime, data)) = url.strip_prefix("data:").and_then(|rest| {
                let (mime, data) = rest.split_once(";base64,")?;
                Some((mime.to_string(), data.to_string()))
            }) else {
                continue;
            };
            output.push(json!({ "type": "image", "mimeType": mime, "data": data }));
        }
    }
    let mut result = json!({
        "provider": model.provider,
        "model": model.id,
        "output": output,
        "stopReason": "stop",
    });
    if let Some(usage) = crate::provider::images::parse_usage(v.get("usage"), &model.cost) {
        result["usage"] = usage;
    }
    (true, Some(result.to_string()))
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
    /// on the dispatch yielding. A busy-waiting dispatch (blocks its thread,
    /// never Pending) stands in for the Windows one on ANY platform: the
    /// old shape runs to completion (the bug), the new shape settles at the
    /// deadline (the fix).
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
        // the race settles at the deadline (the host task yields, so the
        // timer is pollable; the dispatch occupies a blocking-pool thread,
        // not a worker).
        let started = Instant::now();
        let rt_handle = tokio::runtime::Handle::current();
        let mut worker = tokio::task::spawn_blocking(move || {
            rt_handle.block_on(async {
                std::thread::sleep(Duration::from_millis(600));
                "completed"
            })
        });
        let settled = tokio::select! {
            biased;
            r = &mut worker => format!("dispatch:{r:?}"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => "deadline".to_string(),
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

    /// E5S11: the classifier context validation (upstream
    /// `checkClassifierContext`) — the valid shape passes; each mistake
    /// rejects with the expected-shape message.
    #[test]
    fn classifier_context_validation() {
        let ok = json!({
            "state": {"message": "hi"},
            "questions": {
                "approved": {"type": "bool", "instructions": "Ok?", "criteria": {"true": "yes", "false": "no"}},
                "mood": {"type": "choice", "instructions": "Mood?", "criteria": {"up": "good", "down": "bad"}},
                "urgency": {"type": "score", "instructions": "How soon?", "criteria": ["low", "high"]},
            },
        });
        assert!(check_classifier_context(Some(&ok)).is_ok());
        // No context / wrong shapes.
        let e = check_classifier_context(None).unwrap_err();
        assert!(
            e.contains("expects a context object as its second argument"),
            "{e}"
        );
        let mut no_state = ok.clone();
        no_state.as_object_mut().unwrap().remove("state");
        let e = check_classifier_context(Some(&no_state)).unwrap_err();
        assert!(e.contains("context.state must be an object"), "{e}");
        let mut empty_q = ok.clone();
        empty_q["questions"] = json!({});
        let e = check_classifier_context(Some(&empty_q)).unwrap_err();
        assert!(
            e.contains("context.questions must map question IDs to questions"),
            "{e}"
        );
        // A choice question with non-string criteria values.
        let mut bad_choice = ok.clone();
        bad_choice["questions"]["mood"]["criteria"] = json!({"up": 1});
        let e = check_classifier_context(Some(&bad_choice)).unwrap_err();
        assert!(
            e.contains("criteria must map each label to its meaning"),
            "{e}"
        );
        // A bool question whose criteria are not { true, false }.
        let mut bad_bool = ok.clone();
        bad_bool["questions"]["approved"]["criteria"] = json!({"y": "yes"});
        let e = check_classifier_context(Some(&bad_bool)).unwrap_err();
        assert!(
            e.contains("criteria must be { true: string, false: string }"),
            "{e}"
        );
        // An unknown question type.
        let mut bad_type = ok.clone();
        bad_type["questions"]["approved"]["type"] = json!("rank");
        let e = check_classifier_context(Some(&bad_type)).unwrap_err();
        assert!(
            e.contains("must be \"choice\", \"score\", or \"bool\""),
            "{e}"
        );
        // Bug round 1: a question missing `type` reads "undefined" (upstream
        // `JSON.stringify(undefined)`), not "null".
        let mut no_type = ok.clone();
        no_type["questions"]["approved"]
            .as_object_mut()
            .unwrap()
            .remove("type");
        let e = check_classifier_context(Some(&no_type)).unwrap_err();
        assert!(
            e.contains(".type must be \"choice\", \"score\", or \"bool\", got undefined"),
            "{e}"
        );
        // A malformed image block.
        let mut bad_img = ok.clone();
        bad_img["images"] = json!([{"type": "image", "data": "x"}]);
        let e = check_classifier_context(Some(&bad_img)).unwrap_err();
        assert!(e.contains("must be an image block"), "{e}");
    }

    /// E5S11: the image context validation (upstream `checkImagesContext`).
    #[test]
    fn images_context_validation() {
        let ok = json!({"input": [{"type": "text", "text": "a fox"}]});
        assert!(check_images_context(Some(&ok)).is_ok());
        // An image reference block is valid too.
        let with_image = json!({"input": [
            {"type": "text", "text": "edit"},
            {"type": "image", "data": "QUJD", "mimeType": "image/png"},
        ]});
        assert!(check_images_context(Some(&with_image)).is_ok());
        let e = check_images_context(None).unwrap_err();
        assert!(
            e.contains("expects a context object as its second argument"),
            "{e}"
        );
        let empty = json!({"input": []});
        let e = check_images_context(Some(&empty)).unwrap_err();
        assert!(
            e.contains("context.input must be a non-empty array of blocks, got an empty array"),
            "{e}"
        );
        // The `{ prompt }` mistake upstream names — a missing input reads
        // "undefined" (upstream `describeValue(undefined)`), not "null".
        let prompt = json!({"prompt": "a fox"});
        let e = check_images_context(Some(&prompt)).unwrap_err();
        assert!(
            e.contains("context.input must be a non-empty array of blocks, got undefined"),
            "{e}"
        );
        // Bug round 1: a bad block is named per index (upstream
        // `context.input[1] must be a text or image block`), never hidden
        // in the generic array message.
        let bad_block = json!({"input": [{"type": "video", "src": "x"}]});
        let e = check_images_context(Some(&bad_block)).unwrap_err();
        assert!(
            e.contains("context.input[0] must be a text or image block"),
            "{e}"
        );
        let mixed = json!({"input": [
            {"type": "text", "text": "a fox"},
            {"type": "video", "src": "x"},
        ]});
        let e = check_images_context(Some(&mixed)).unwrap_err();
        assert!(
            e.contains("context.input[1] must be a text or image block"),
            "{e}"
        );
    }

    /// E5S11 bug round 1 — the wrong-role reject carries the upstream
    /// article on BOTH types (upstream `runModelCall`'s `withArticle`), and
    /// the first-argument message distinguishes the missing argument
    /// ("undefined") from an explicit null ("null", what a spread
    /// `undefined` collapses to).
    #[test]
    fn resolve_model_call_message_shapes() {
        let registry = crate::registry::ModelRegistry::bundled();
        // gpt-6-luna resolves as chat in the frozen catalog (its classifier
        // entry is shadowed by the chat twin in the dedupe).
        let e = resolve_model_call(
            registry,
            &[json!({"provider": "openai", "id": "gpt-6-luna"})],
            "models.classify",
            "classifier",
        )
        .unwrap_err();
        assert!(
            e.contains("\"openai/gpt-6-luna\" is a chat model, not a classifier model."),
            "{e}"
        );
        // The image type takes "an" on both sides.
        let e = resolve_model_call(
            registry,
            &[json!({"provider": "openrouter", "id": "google/gemini-2.5-flash-image"})],
            "models.classify",
            "classifier",
        )
        .unwrap_err();
        assert!(
            e.contains("\"openrouter/google/gemini-2.5-flash-image\" is an image model, not a classifier model."),
            "{e}"
        );
        // Missing argument → "undefined" + the getModelOfType hint; an
        // explicit null → "null" (same hint — upstream checks both).
        let e = resolve_model_call(registry, &[], "models.classify", "classifier").unwrap_err();
        assert!(
            e.contains("models.classify() expects a classifier model as its first argument, got undefined."),
            "{e}"
        );
        assert!(
            e.contains("models.getModelOfType() returns undefined for an unknown provider or id."),
            "{e}"
        );
        let e = resolve_model_call(registry, &[Value::Null], "models.classify", "classifier")
            .unwrap_err();
        assert!(
            e.contains("first argument, got null. models.getModelOfType() returns undefined"),
            "{e}"
        );
    }

    /// E5S11 bug round 1 — `describe_value` carries the upstream
    /// `describeValue` ", ..." marker past six object keys.
    #[test]
    fn describe_value_truncates_past_six_keys() {
        let six = json!({"a": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6});
        assert_eq!(describe_value(&six), "{ a, b, c, d, e, f }");
        let seven = json!({"a": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6, "g": 7});
        assert_eq!(describe_value(&seven), "{ a, b, c, d, e, f, ... }");
    }
}
