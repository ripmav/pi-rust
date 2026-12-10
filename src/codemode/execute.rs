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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Upstream `DEFAULT_MAX_OUTPUT_TOKENS`.
const DEFAULT_MAX_OUTPUT_TOKENS: i64 = 10_000;
/// Upstream `CHARS_PER_TOKEN` (the output budget is in estimated tokens).
const CHARS_PER_TOKEN: i64 = 4;
// Upstream `ARGS_PREVIEW_CHARS` / `ERROR_PREVIEW_CHARS` live in the sandbox
// (call records); the model-call cost is not tracked here (classifiers are
// E5S11).

/// The typed error `models.classify()` / `models.generateImages()` reject with
/// until E5S11 ports the classifier/image runtime (the task: a typed JS error
/// naming E5S11, never a stubbed result).
const E5S11_CLASSIFY: &str = "models.classify() is not available in pi-rust yet: the classifier runtime (upstream ModelRegistry.classify) is tracked as E5S11 and has no stub here. Use models.getModelsOfType(\"classifier\") to list the catalog classifiers.";
const E5S11_IMAGES: &str = "models.generateImages() is not available in pi-rust yet: the image-generation runtime (upstream ModelRegistry.generateImages) is tracked as E5S11 and has no stub here. Use models.getModelsOfType(\"image\") to list the catalog image models.";

/// Run one codemode script. Never aborts the run: a script failure (bad
/// options, a script error, a timeout, a sandbox failure) is an error tool
/// result that keeps the partial output, like upstream.
pub async fn execute(ctx: &Core, tool_call_id: &str, input: &Value) -> ExecResult {
    let started = Instant::now();
    let code_raw = match input.get("code").and_then(Value::as_str) {
        Some(c) => c,
        None => return ExecResult::err("codemode input needs a `code` string".into()),
    };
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
    let output_schemas: HashMap<String, Value> = defs
        .iter()
        .filter_map(|t| {
            let name = t.get("name").and_then(Value::as_str)?;
            Some((name.to_string(), t.get("outputSchema").cloned()?))
        })
        .collect();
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
    let stop_drv = stop.clone();
    let handle = std::thread::spawn(move || sandbox::run_driver(spec, stop_drv, req_tx, res_rx));

    let deadline = timeout_ms.map(|t| Instant::now() + Duration::from_millis(t.max(1) as u64));
    let mut timed_out = false;
    let mut seq: i64 = 0;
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
                let (ok, payload) =
                    dispatch(ctx, tool_call_id, &call, &mut seq, &output_schemas).await;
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
    seq: &mut i64,
    output_schemas: &HashMap<String, Value>,
) -> (bool, Option<String>) {
    if call.target == "global" {
        return models_call(ctx, call);
    }
    // A nested tool call: the normal pipeline (upstream `ctx.executeTool`).
    *seq += 1;
    let nested_id = format!("{tool_call_id}/{seq}");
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
}
