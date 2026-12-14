//! E5S17 (ADR 0007 / D22): the core-native `codemode` built-in — the port of
//! upstream `packages/coding-agent/src/extensions/codemode` + the
//! `packages/codemode` sandbox (pin 64a15f4).
//!
//! The script surface is the verbatim upstream JS prelude (`prelude.js`,
//! [`sandbox`]), injected into an embedded QuickJS runtime (`rquickjs`); the
//! host side — the tool bridge (nested calls through the agent-loop pipeline),
//! `models.*`, `store()`/`load()` (`codemode-store` session entries), the
//! `// @options:` parse, and the result formatting — is Rust ([`execute`]).
//!
//! Sandbox contract (ADR 0007, not re-decided): scripts get ONLY the prelude
//! surface (`tools`/`ALL_TOOLS`, `text`/`image`/`exit`, `store`/`load`,
//! `console.*`, `models.*`) — no fs/net/timers from JS; the Rust host is the
//! only bridge.

pub mod execute;
mod sandbox;

use serde_json::{json, Value};

/// Upstream `CODEMODE_TOOL_NAME` — models rely on the name.
pub const CODEMODE_TOOL_NAME: &str = "codemode";
/// Upstream `CODEMODE_STORE_ENTRY_TYPE` — one script's `store()` writes.
pub const CODEMODE_STORE_ENTRY_TYPE: &str = "codemode-store";
/// Upstream `CODEMODE_DOCS_PATH` (`join(getDocsPath(), "codemode.md")`).
pub const CODEMODE_DOCS_PATH: &str = "docs/codemode.md";
/// Upstream `DEFAULT_CODEMODE_INLINE_BUDGET` =
/// `SETTINGS_DEFAULTS.codemode.inlineBudget` (settings-defaults.ts): the tool
/// declarations share a budget of 3000 estimated tokens — the budget is always
/// applied, unset setting included.
pub const DEFAULT_INLINE_BUDGET: usize = 3000;

/// Upstream `codemodeSchema`: the only input is the raw JavaScript `code`.
pub fn definition(description: &str) -> Value {
    json!({
        "name": CODEMODE_TOOL_NAME,
        "label": CODEMODE_TOOL_NAME,
        "description": description,
        "parameters": {
            "type": "object",
            "properties": {
                "code": { "type": "string", "description": "Raw JavaScript source." },
            },
            "required": ["code"],
        },
        // Scripts must not start other scripts (upstream `exposure: model-only`
        // + `getCodemodeCallableTools` filters codemode out of the callable set).
        "exposure": "model-only",
    })
}

/// Upstream `toCodemodeIdentifier`: characters that are not valid in a
/// JavaScript identifier become `_` (`mcp__docs__search` stays, `my-tool`
/// becomes `my_tool`).
pub fn to_identifier(name: &str) -> String {
    let mut out = String::new();
    for (i, ch) in name.chars().enumerate() {
        let valid = if i == 0 {
            ch.is_ascii_alphabetic() || ch == '_' || ch == '$'
        } else {
            ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
        };
        out.push(if valid { ch } else { '_' });
    }
    if out.is_empty() {
        "_".to_string()
    } else {
        out
    }
}

// ---------------------------------------------------------------------------
// // @options: source parse (upstream packages/codemode/src/source.ts)
// ---------------------------------------------------------------------------

/// Upstream `CODEMODE_OPTIONS_PREFIX`.
pub const CODEMODE_OPTIONS_PREFIX: &str = "// @options:";
/// Upstream `MAX_TIMEOUT_MS` (the largest `setTimeout` delay).
const MAX_TIMEOUT_MS: i64 = 2_147_483_647;

/// The parsed source: the script (options line blanked) + its options.
pub struct ParsedSource {
    /// The script with the options line replaced by an empty line (line
    /// numbers unchanged).
    pub code: String,
    /// Upstream `max_output_tokens`.
    pub max_output_tokens: Option<i64>,
    /// Upstream `timeout_ms`.
    pub timeout_ms: Option<i64>,
}

fn is_safe_integer(v: &Value) -> bool {
    v.as_i64().is_some_and(|n| n >= 0)
}

fn parse_options(directive: &str) -> Result<(Option<i64>, Option<i64>), String> {
    const FIELDS_TEXT: &str = "`max_output_tokens` and `timeout_ms`";
    if directive.is_empty() {
        return Err(format!(
            "@options must be a JSON object with supported fields {FIELDS_TEXT}"
        ));
    }
    let value: Value = serde_json::from_str(directive).map_err(|e| {
        format!("@options must be valid JSON with supported fields {FIELDS_TEXT}: {e}")
    })?;
    let obj = value.as_object().ok_or_else(|| {
        format!("@options must be a JSON object with supported fields {FIELDS_TEXT}")
    })?;
    for key in obj.keys() {
        if key != "max_output_tokens" && key != "timeout_ms" {
            return Err(format!("@options only supports {FIELDS_TEXT}; got `{key}`"));
        }
    }
    let mut max_output_tokens = None;
    let mut timeout_ms = None;
    if let Some(v) = obj.get("max_output_tokens").filter(|v| !v.is_null()) {
        if !is_safe_integer(v) {
            return Err(
                "@options field `max_output_tokens` must be a non-negative safe integer".into(),
            );
        }
        max_output_tokens = v.as_i64();
    }
    if let Some(v) = obj.get("timeout_ms").filter(|v| !v.is_null()) {
        match v.as_i64() {
            Some(n) if n > 0 && n <= MAX_TIMEOUT_MS => timeout_ms = Some(n),
            _ => {
                return Err(format!(
                    "@options field `timeout_ms` must be a positive integer up to {MAX_TIMEOUT_MS}"
                ))
            }
        }
    }
    Ok((max_output_tokens, timeout_ms))
}

/// Upstream `parseCodemodeSource`: split an optional first-line
/// `// @options: {...}` from the script. The options line is replaced by an
/// empty line so reported line numbers match the script as written.
pub fn parse_source(input: &str) -> Result<ParsedSource, String> {
    if input.trim().is_empty() {
        return Err(
            "Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {\"max_output_tokens\": 1000}`."
                .into(),
        );
    }
    let lines: Vec<&str> = input.split('\n').collect();
    if let Some(idx) = lines
        .iter()
        .skip(1)
        .position(|l| l.trim_start().starts_with(CODEMODE_OPTIONS_PREFIX))
    {
        return Err(format!(
            "The {CODEMODE_OPTIONS_PREFIX} line must be the first line of the input; found one on line {}",
            idx + 2
        ));
    }
    let newline = input.find('\n');
    let first_line = lines[0].strip_suffix('\r').unwrap_or(lines[0]);
    let trimmed = first_line.trim_start();
    if !trimmed.starts_with(CODEMODE_OPTIONS_PREFIX) {
        return Ok(ParsedSource {
            code: input.to_string(),
            max_output_tokens: None,
            timeout_ms: None,
        });
    }
    let code = match newline {
        Some(n) => input[n..].to_string(),
        None => String::new(),
    };
    if code.trim().is_empty() {
        return Err(
            "The @options line must be followed by JavaScript source on subsequent lines".into(),
        );
    }
    let (max_output_tokens, timeout_ms) =
        parse_options(trimmed[CODEMODE_OPTIONS_PREFIX.len()..].trim())?;
    Ok(ParsedSource {
        code,
        max_output_tokens,
        timeout_ms,
    })
}

// ---------------------------------------------------------------------------
// The model-facing description (upstream createCodemodeDescription, lean)
// ---------------------------------------------------------------------------

/// Upstream `DESCRIPTION_INTRO` (byte-identical).
const DESCRIPTION_INTRO: &str = "Run JavaScript that calls other tools. The input is raw JavaScript (not JSON, no code fence), run as an async function body in a QuickJS sandbox: top-level `await` and `return` work. No Node, file system, network, or timers.\n- `await tools.<name>({ ...args })` resolves to a string, or an object if the tool's declaration says so, and rejects with an Error on failure. A tool whose declaration returns an object resolves on failure too when it returned that object; check its fields. Calls still running when the script ends are cancelled.\n- Optional first line: `// @options: {\"max_output_tokens\": 10000, \"timeout_ms\": 60000}`";

/// Upstream `describeGlobals`, adjusted for pi-rust: the discovery globals
/// (`searchTools`/`describeTool`/`describeNamespace`) are not ported (E5S17
/// scope); `models` exposes the catalog plus the E5S11 classifier/image
/// wires.
fn describe_globals(models: bool) -> String {
    let mut lines = vec![
        "Globals:".to_string(),
        "- `text(value)`, `image(dataUrlOrImageBlock)`, `console.log(...)`, and top-level `return` add output; `exit()` ends the script. With several text items, each starts with a `==> text N/M <==` line, and `console` lines follow the other output in one `<console_output>` block. `image()` also saves the image to a temp file and the result names its path.".to_string(),
        "- `store(key, value)` and `load(key)` keep JSON values across codemode calls.".to_string(),
        "- `ALL_TOOLS` lists every tool a script can call (`{ name, description }`).".to_string(),
    ];
    if models {
        lines.push(format!(
            "- `models`: the model catalog (`getModelsOfType`/`getAvailableOfType`/`getModelOfType`) plus `classify(model, {{ state, questions }})` and `generateImages(model, {{ input }})`. See {CODEMODE_DOCS_PATH}."
        ));
    }
    lines.join("\n")
}

/// Upstream `CHARS_PER_TOKEN` (the inline budget is in estimated tokens).
const CHARS_PER_TOKEN: usize = 4;

/// The field names of an object schema, `{ output, exit_code, full_output_path? }`
/// style (one level deep; upstream `describeFields`). Undefined for non-objects.
fn describe_fields(schema: &Value) -> Option<String> {
    let props = schema.get("properties")?.as_object()?;
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let fields: Vec<String> = props
        .iter()
        .map(|(name, field)| {
            let ty = field.get("type").and_then(Value::as_str).unwrap_or("value");
            let req = if required.contains(&name.as_str()) {
                ""
            } else {
                "?"
            };
            format!("{name}{req}: {ty}")
        })
        .collect();
    Some(format!("{{ {} }}", fields.join(", ")))
}

/// One tool section: `### \`jsName\` (\`raw name\`)` (the raw name only when the
/// identifier differs) + the description + what the call resolves to.
fn tool_section(tool: &Value) -> Option<String> {
    let name = tool.get("name").and_then(Value::as_str)?;
    let id = to_identifier(name);
    let description = tool
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let heading = if id == name {
        format!("### `{id}`")
    } else {
        format!("### `{id}` (`{name}`)")
    };
    let resolves = match describe_fields(tool.get("parameters").unwrap_or(&json!({}))) {
        Some(fields) => format!("\n\nCodemode: `tools.{id}(args)` — args: `{fields}`."),
        None => String::new(),
    };
    Some(format!("{heading}\n{description}{resolves}"))
}

/// Upstream `createCodemodeDescription` (lean): the intro, the globals, and one
/// section per listed tool. `inline_budget` (estimated tokens) drops the tool
/// sections that do not fit (like upstream's deferred tools); `None` applies
/// [`DEFAULT_INLINE_BUDGET`] — upstream always applies a budget
/// (`getInlineBudget() ?? DEFAULT_CODEMODE_INLINE_BUDGET`), unset is not
/// "list all".
///
/// pi-rust lists the model's callable tools (the merged declarations minus
/// codemode itself); the upstream namespace grouping rides the tool order (the
/// core has no per-tool namespace map for built-ins).
pub fn description(tools: &[Value], models: bool, inline_budget: Option<usize>) -> String {
    let declarations: Vec<&Value> = tools
        .iter()
        .filter(|t| t.get("name").and_then(Value::as_str) != Some(CODEMODE_TOOL_NAME))
        .collect();
    let mut sections = vec![DESCRIPTION_INTRO.to_string(), describe_globals(models)];
    if declarations.is_empty() {
        return sections.join("\n\n");
    }
    let entries: Vec<(String, String)> = declarations
        .iter()
        .filter_map(|t| {
            let section = tool_section(t)?;
            let cost = section.chars().count().div_ceil(CHARS_PER_TOKEN);
            Some((section, cost.to_string()))
        })
        .collect();
    // Budget selection: keep sections (in order) while they fit; the rest are
    // "not listed". Unset → [`DEFAULT_INLINE_BUDGET`] (upstream always applies
    // a budget). (Upstream's round-robin namespace grouping needs a per-tool
    // namespace map the core does not carry for built-ins.)
    let mut shown: Vec<String> = Vec::new();
    let mut dropped = 0;
    let mut remaining = inline_budget.unwrap_or(DEFAULT_INLINE_BUDGET);
    for (section, cost) in &entries {
        let cost: usize = cost.parse().unwrap_or(0);
        if cost <= remaining {
            shown.push(section.clone());
            remaining -= cost;
        } else {
            dropped += 1;
        }
    }
    let mut tool_sections = vec!["Nested tools:".to_string()];
    if dropped > 0 {
        tool_sections.push(format!("({dropped} tools not listed)"));
    }
    for s in shown {
        tool_sections.push(s);
    }
    sections.push(tool_sections.join("\n\n"));
    sections.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_matches_upstream() {
        assert_eq!(to_identifier("mcp__docs__search"), "mcp__docs__search");
        assert_eq!(to_identifier("my-tool"), "my_tool");
        assert_eq!(to_identifier("a.b"), "a_b");
        assert_eq!(to_identifier(""), "_");
        // A leading digit is invalid: it becomes `_`, and the rest follow (the
        // first-char rule applies only while the output is still empty).
        assert_eq!(to_identifier("9lives"), "_lives");
    }

    #[test]
    fn parse_source_plain() {
        let p = parse_source("text('x');").unwrap();
        assert_eq!(p.code, "text('x');");
        assert_eq!(p.max_output_tokens, None);
        assert_eq!(p.timeout_ms, None);
    }

    #[test]
    fn parse_source_options_first_line() {
        let p = parse_source(
            "// @options: {\"max_output_tokens\": 100, \"timeout_ms\": 5000}\ntext('x');",
        )
        .unwrap();
        // The options line is blanked, so line numbers are unchanged.
        assert_eq!(p.code, "\ntext('x');");
        assert_eq!(p.max_output_tokens, Some(100));
        assert_eq!(p.timeout_ms, Some(5000));
    }

    #[test]
    fn parse_source_rejects() {
        assert!(parse_source("   ").is_err());
        assert!(parse_source("text('x')\n// @options: {}").is_err());
        assert!(parse_source("// @options: not json\ntext('x');").is_err());
        assert!(parse_source("// @options: {\"bogus\": 1}\ntext('x');").is_err());
        assert!(parse_source("// @options: {\"timeout_ms\": 0}\ntext('x');").is_err());
        assert!(parse_source("// @options: {\"max_output_tokens\": 10}").is_err());
    }

    #[test]
    fn description_lists_tools_and_budget() {
        let tools = vec![
            json!({"name": "read", "description": "Read a file.", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}}),
            json!({"name": "my-tool", "description": "A tool.", "parameters": {"type": "object"}}),
        ];
        let d = description(&tools, true, None);
        assert!(d.contains("### `read`"));
        assert!(d.contains("### `my_tool` (`my-tool`)"));
        assert!(d.contains("models"));
        // A zero budget lists no tool sections.
        let d0 = description(&tools, false, Some(0));
        assert!(d0.contains("tools not listed"));
        assert!(!d0.contains("### `read`"));
    }

    #[test]
    fn description_default_budget_is_upstream_3000() {
        // Gap 2: unset inlineBudget applies the upstream default
        // (SETTINGS_DEFAULTS.codemode.inlineBudget = 3000), not "list all".
        let tools: Vec<Value> = (0..40)
            .map(|i| {
                json!({
                    "name": format!("tool_{i}"),
                    "description": "d".repeat(4000),
                    "parameters": {"type": "object"}
                })
            })
            .collect();
        let d_default = description(&tools, false, None);
        assert!(
            d_default.contains("tools not listed"),
            "the unset budget must drop the sections that do not fit"
        );
        // Unset behaves exactly like an explicit 3000-token budget.
        assert_eq!(
            d_default,
            description(&tools, false, Some(DEFAULT_INLINE_BUDGET))
        );
        // The default constant matches the upstream settings default.
        assert_eq!(DEFAULT_INLINE_BUDGET, 3000);
    }
}
