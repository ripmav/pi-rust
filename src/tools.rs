use serde_json::{json, Value};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use crate::edit_diff;

/// Upstream read-tool caps (truncate.ts): 2000 lines or 50KB, whichever is hit first.
const DEFAULT_MAX_LINES: usize = 2000;
const DEFAULT_MAX_BYTES: usize = 50 * 1024;

// --- E5S4 (part 2): tool selection (upstream settings-manager.ts, sdk.ts,
// cli/args.ts + mcp-servers.ts name matching, pinned commit). ---

/// Upstream `isToolModifier`: a `+name` or `-name` entry.
pub fn is_tool_modifier(entry: &str) -> bool {
    entry.starts_with('+') || entry.starts_with('-')
}

/// Upstream `getToolListError` (the `--tools` list validation).
pub fn tool_list_error(entries: &[String]) -> Option<String> {
    let modifiers: Vec<&String> = entries.iter().filter(|e| is_tool_modifier(e)).collect();
    if modifiers.is_empty() {
        return None;
    }
    if modifiers.len() < entries.len() {
        return Some("tool names cannot be mixed with +name or -name entries".into());
    }
    let pattern = modifiers.iter().find(|e| e.contains('*'));
    if let Some(p) = pattern {
        return Some(format!(
            "+name and -name entries take exact tool names, not patterns: {p}"
        ));
    }
    None
}

/// Upstream `applyToolModifiers`: `+name` adds, `-name` removes, in order.
pub fn apply_tool_modifiers(base: &[String], entries: &[String]) -> Vec<String> {
    let mut out: Vec<String> = base.to_vec();
    for e in entries {
        if let Some(n) = e.strip_prefix('+') {
            if !out.iter().any(|x| x == n) {
                out.push(n.to_string());
            }
        } else if let Some(n) = e.strip_prefix('-') {
            out.retain(|x| x != n);
        }
    }
    out
}

/// Upstream `resolveDefaultTools` (the `defaultTools` setting): plain names
/// replace the inherited selection; an all-modifier list (or an empty
/// list) modifies/removes from the default.
pub fn resolve_default_tools(entries: &[String]) -> Vec<String> {
    let plain: Vec<String> = entries
        .iter()
        .filter(|e| !is_tool_modifier(e))
        .cloned()
        .collect();
    let base: Vec<String> = if !plain.is_empty() || entries.is_empty() {
        plain
    } else {
        default_tool_names()
            .into_iter()
            .map(str::to_string)
            .collect()
    };
    apply_tool_modifiers(&base, entries)
}

/// Upstream `toolPatternRegExp`: `*` matches any characters, everything
/// else literal (the regex metachars are escaped there; a two-pointer
/// `*`-glob is the same language).
fn glob_match(pattern: &str, s: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let sc: Vec<char> = s.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while si < sc.len() {
        if pi < p.len() && p[pi] == sc[si] {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Upstream `createToolNameMatcher`: exact names + `*` patterns.
pub fn tool_name_matches(entries: &[String], name: &str) -> bool {
    entries.iter().any(|e| {
        if e.contains('*') {
            glob_match(e, name)
        } else {
            e == name
        }
    })
}

/// The startup tool selection (upstream sdk.ts's
/// `defaultToolNames`/`selectedToolNames`/`allowedToolNames`/
/// `initialActiveToolNames` computation, resolved against the startup
/// state). Applied by `agent::merged_tool_defs` per run (the live MCP/
/// extension sets) and restored by the session-start reset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolSelection {
    /// The initially-active built-ins (default: the upstream four).
    pub builtins: Vec<String>,
    /// MCP tools: `None` = all kept, `Some(list)` = the name/pattern
    /// allowlist (empty list = none; a plain `--tools` list without an
    /// `mcp__` entry keeps MCP — the list holds the `mcp__` entries
    /// only, so MCP names must match one of them).
    pub mcp_allowed: Option<Vec<String>>,
    /// Extension/other (non-builtin, non-MCP) tools: same shape as
    /// `mcp_allowed`.
    pub ext_allowed: Option<Vec<String>>,
    /// `--exclude-tools`: removed from the registry entirely (built-ins,
    /// MCP, extension — upstream `_isAllowedTool`'s exclude check).
    pub exclude: Option<Vec<String>>,
}

impl ToolSelection {
    pub fn mcp_active(&self, name: &str) -> bool {
        match &self.mcp_allowed {
            None => true,
            Some(list) => tool_name_matches(list, name),
        }
    }
    pub fn ext_active(&self, name: &str) -> bool {
        match &self.ext_allowed {
            None => true,
            Some(list) => tool_name_matches(list, name),
        }
    }
    pub fn excluded(&self, name: &str) -> bool {
        self.exclude
            .as_deref()
            .is_some_and(|list| tool_name_matches(list, name))
    }
}

/// Upstream sdk.ts (pinned): the startup tool selection from the
/// `defaultTools` setting (already `resolve_default_tools`-shaped or the
/// raw list — the resolver is applied here), the `--tools`/`--exclude-tools`
/// lists and the `--no-tools`/`--no-builtin-tools` flags.
pub fn compute_tool_selection(
    setting: Option<Vec<String>>,
    cli_tools: Option<Vec<String>>,
    cli_exclude: Option<Vec<String>>,
    no_tools: bool,
    no_builtin_tools: bool,
) -> ToolSelection {
    let resolved_setting: Option<Vec<String>> = setting.map(|s| resolve_default_tools(&s));
    // `noTools` empties the DEFAULT selection (both forms — the setting is
    // not consulted); an explicit `--tools` list still works under both.
    let base_names: Vec<String> = if no_tools || no_builtin_tools {
        Vec::new()
    } else {
        resolved_setting.clone().unwrap_or_else(|| {
            default_tool_names()
                .into_iter()
                .map(str::to_string)
                .collect()
        })
    };
    let is_modifier_list = cli_tools
        .as_deref()
        .is_some_and(|t| t.iter().any(|e| is_tool_modifier(e)));
    // A `--tools` list of only `+name`/`-name` entries changes the default
    // selection instead of replacing it.
    let selected: Option<Vec<String>> = if is_modifier_list {
        Some(apply_tool_modifiers(
            &base_names,
            cli_tools.as_ref().unwrap(),
        ))
    } else {
        cli_tools.clone()
    };
    let exclude = cli_exclude.clone();
    let is_excluded = |n: &String| exclude.as_deref().is_some_and(|l| tool_name_matches(l, n));
    // Initial active built-ins (upstream `initialActiveToolNames`), with
    // the excludes applied.
    let builtins: Vec<String> = (selected.clone().unwrap_or(base_names))
        .into_iter()
        .filter(|n| !is_excluded(n))
        .collect();
    // The allowlist (upstream `allowedToolNames`): filters MCP + extension
    // tools. `--no-tools` (all) without `--tools` = nothing allowed.
    let (mcp_allowed, ext_allowed): (Option<Vec<String>>, Option<Vec<String>>) =
        if let Some(list) = &selected {
            if is_modifier_list {
                // Upstream: modifiers + no `--no-tools` → no allowlist at
                // all; modifiers + `--no-tools` → the selection is the
                // allowlist.
                if no_tools {
                    let mcp: Vec<String> = list
                        .iter()
                        .filter(|e| e.starts_with("mcp__"))
                        .cloned()
                        .collect();
                    (Some(mcp), Some(list.clone()))
                } else {
                    (None, None)
                }
            } else {
                // A plain allowlist keeps MCP unless an entry starts with
                // `mcp__` (upstream `_allowlistFiltersMcp`); extension
                // tools must be listed.
                let mcp: Vec<String> = list
                    .iter()
                    .filter(|e| e.starts_with("mcp__"))
                    .cloned()
                    .collect();
                (
                    if mcp.is_empty() { None } else { Some(mcp) },
                    Some(list.clone()),
                )
            }
        } else if no_tools {
            (Some(Vec::new()), Some(Vec::new()))
        } else {
            (None, None)
        };
    ToolSelection {
        builtins,
        mcp_allowed,
        ext_allowed,
        exclude,
    }
}

/// The default built-in tool names (upstream `DEFAULT_TOOL_NAMES`, the v0
/// order). The model's DEFAULT set: these built-ins + all MCP/extension
/// tools; the full registry (E5S4: eight built-ins) is reachable through
/// the active-set override (tool selection).
pub fn default_tool_names() -> Vec<&'static str> {
    vec!["bash", "read", "write", "edit"]
}

/// v0 built-in tools: `bash`, `read`, `write`, `edit`; E5S4: the remaining
/// upstream built-ins `grep`, `find`, `ls`, `powershell` (upstream
/// `core/tools/*.ts`, pinned commit — the goldens in
/// `tests/fixtures/tool-schemas/` pin byte-equality). E5S17 gap 1: `bash`
/// carries the upstream `outputSchema` (bash.ts `bashOutputSchema`) — the
/// codemode bridge resolves a declared tool's structured content (WP-802:
/// the bash structured content lives in the result `details`).
pub fn schemas() -> Vec<Value> {
    vec![
        json!({"name":"bash","description":"Execute a bash command in the current working directory. Returns stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.","parameters":{"type":"object","properties":{"command":{"type":"string","description":"Shell command to execute"},"timeout":{"type":"number","description":"Timeout in seconds (optional, no default timeout)"}},"required":["command"]},"outputSchema":{"type":"object","properties":{"output":{"type":"string","description":"Combined stdout and stderr, possibly truncated"},"truncated":{"type":"boolean"},"full_output_path":{"type":"string","description":"Full output, when truncated"},"exit_code":{"type":"number"},"wall_time_seconds":{"type":"number"}},"required":["output","truncated","exit_code","wall_time_seconds"]}}),
        json!({"name":"read","description":"Read the contents of a file. Supports text files and images (jpg, png, gif, webp, bmp). Images are sent as attachments. For text files, output is truncated to 2000 lines or 50KB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.","parameters":{"type":"object","properties":{"path":{"type":"string","description":"Path to the file to read (relative or absolute)"},"offset":{"type":"number","description":"Line number to start reading from (1-indexed)"},"limit":{"type":"number","description":"Maximum number of lines to read"}},"required":["path"]}}),
        json!({"name":"write","description":"Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.","parameters":{"type":"object","properties":{"path":{"type":"string","description":"Path to the file to write (relative or absolute)"},"content":{"type":"string","description":"Content to write to the file"}},"required":["path","content"]}}),
        json!({"name":"edit","description":"Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.","parameters":{"type":"object","properties":{"path":{"type":"string","description":"Path to the file to edit (relative or absolute)"},"edits":{"type":"array","description":"One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.","items":{"type":"object","properties":{"oldText":{"type":"string","description":"Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call."},"newText":{"type":"string","description":"Replacement text for this targeted edit."}},"required":["oldText","newText"]}}},"required":["path","edits"]}}),
        json!({"name":"grep","description":"Search file contents for a pattern. Returns matching lines with file paths and line numbers. Respects .gitignore. Output is truncated to 100 matches or 50KB (whichever is hit first). Long lines are truncated to 500 chars.","parameters":{"type":"object","properties":{"pattern":{"type":"string","description":"Search pattern (regex or literal string)"},"path":{"type":"string","description":"Directory or file to search (default: current directory)"},"glob":{"type":"string","description":"Filter files by glob pattern relative to path, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth"},"ignoreCase":{"type":"boolean","description":"Case-insensitive search (default: false)"},"literal":{"type":"boolean","description":"Treat pattern as literal string instead of regex (default: false)"},"context":{"type":"number","description":"Number of lines to show before and after each match (default: 0)"},"limit":{"type":"number","description":"Maximum number of matches to return (default: 100)"}},"required":["pattern"]}}),
        json!({"name":"find","description":"Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to 1000 results or 50KB (whichever is hit first).","parameters":{"type":"object","properties":{"pattern":{"type":"string","description":"Glob pattern relative to the search directory, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth"},"path":{"type":"string","description":"Directory to search in (default: current directory)"},"limit":{"type":"number","description":"Maximum number of results (default: 1000)"}},"required":["pattern"]}}),
        json!({"name":"ls","description":"List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to 500 entries or 50KB (whichever is hit first).","parameters":{"type":"object","properties":{"path":{"type":"string","description":"Directory to list (default: current directory)"},"limit":{"type":"number","description":"Maximum number of entries to return (default: 500)"}}}}),
        json!({"name":"powershell","description":"Execute a PowerShell command in the current working directory. Returns stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.","parameters":{"type":"object","properties":{"command":{"type":"string","description":"Shell command to execute"},"timeout":{"type":"number","description":"Timeout in seconds (optional, no default timeout)"}},"required":["command"]}}),
    ]
}

pub fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        "bash" | "read" | "write" | "edit" | "grep" | "find" | "ls" | "powershell"
    )
}

/// Upstream registry precedence (agent-session _refreshToolRegistry): extension
/// tools override built-ins with the same name (shadowing) — a shadowed
/// built-in keeps its position, new extension tools append after it.
pub fn merge_with_extensions(builtins: Vec<Value>, ext: Vec<Value>) -> Vec<Value> {
    let mut defs = builtins;
    for e in ext {
        let Some(name) = e.get("name").and_then(Value::as_str) else {
            defs.push(e);
            continue;
        };
        match defs
            .iter()
            .position(|d| d.get("name").and_then(Value::as_str) == Some(name))
        {
            Some(i) => defs[i] = e,
            None => defs.push(e),
        }
    }
    defs
}

pub struct ExecResult {
    pub content: Value,
    pub details: Value,
    pub is_error: bool,
    /// Terminate hint from an extension `AgentToolResult` (built-ins never set it).
    pub terminate: bool,
}

impl ExecResult {
    pub(crate) fn text(t: String) -> Self {
        Self {
            content: json!([{"type":"text","text":t}]),
            details: json!({}),
            is_error: false,
            terminate: false,
        }
    }
    pub(crate) fn err(t: String) -> Self {
        let mut r = Self::text(t);
        r.is_error = true;
        r
    }
}

/// E5S21 (upstream bash.ts `resolveSpawnContext`, pinned): the session
/// metadata the bash tool injects as `PI_*` environment variables into the
/// shell child — plus the settings `shellPath`. All-None = the pre-E5S21
/// behavior (inherited env, platform default shell).
#[derive(Debug, Clone, Default)]
pub struct BashEnv {
    /// Settings `shellPath` (`~` already expanded); None = platform default.
    pub shell_path: Option<String>,
    /// `PI_SESSION_ID` — the current session id.
    pub session_id: Option<String>,
    /// `PI_SESSION_FILE` — the current session file.
    pub session_file: Option<String>,
    /// `PI_PROVIDER` — the active model's provider.
    pub provider: Option<String>,
    /// `PI_MODEL` — the active model's id.
    pub model: Option<String>,
    /// `PI_REASONING_LEVEL` — the active thinking level (None: unset).
    pub reasoning_level: Option<String>,
}

/// E5S21: apply the `PI_*` session env to the shell child — upstream
/// bash.ts deletes the inherited markers first (a nested pi must not leak
/// the parent's session), then re-adds the CURRENT session's values.
fn apply_session_env(cmd: &mut tokio::process::Command, env: &BashEnv) {
    cmd.env_remove("PI_SESSION_ID");
    cmd.env_remove("PI_SESSION_FILE");
    cmd.env_remove("PI_PROVIDER");
    cmd.env_remove("PI_MODEL");
    cmd.env_remove("PI_REASONING_LEVEL");
    if let Some(v) = &env.session_id {
        cmd.env("PI_SESSION_ID", v);
    }
    if let Some(v) = &env.session_file {
        cmd.env("PI_SESSION_FILE", v);
    }
    if let Some(v) = &env.provider {
        cmd.env("PI_PROVIDER", v);
    }
    if let Some(v) = &env.model {
        cmd.env("PI_MODEL", v);
    }
    if let Some(v) = &env.reasoning_level {
        cmd.env("PI_REASONING_LEVEL", v);
    }
}

/// `execute` with the bash tool's session env (E5S21).
pub async fn execute(name: &str, input: &Value) -> ExecResult {
    execute_env(name, input, &BashEnv::default()).await
}

/// `execute` with the bash tool's session env (E5S21).
pub async fn execute_env(name: &str, input: &Value, bash_env: &BashEnv) -> ExecResult {
    match name {
        "bash" => bash(input, bash_env).await,
        "read" => read(input),
        "write" => write(input),
        "edit" => edit(input),
        "grep" => grep_tool(input).await,
        "find" => find_tool(input).await,
        "ls" => ls_tool(input),
        "powershell" => powershell(input).await,
        _ => ExecResult::err(format!("unknown built-in tool: {name}")),
    }
}

/// Upstream `bash` limits (truncate.ts): keep the LAST 2000 lines / 50KB (whichever is hit
/// first) — bash output is tail-truncated, unlike `read` which is head-truncated.
const BASH_MAX_LINES: usize = 2000;
const BASH_MAX_BYTES: usize = 50 * 1024;

/// The tail truncation result in the exact upstream `TruncationResult` shape (tail variant).
struct TailTruncation {
    content: String,
    truncated_by: &'static str,
    total_lines: usize,
    total_bytes: u64,
    output_lines: usize,
    output_bytes: usize,
    last_line_partial: bool,
    last_line_bytes: u64,
    full_output_path: PathBuf,
}

impl TailTruncation {
    fn to_json(&self) -> Value {
        json!({
            "content": self.content,
            "truncated": true,
            "truncatedBy": self.truncated_by,
            "totalLines": self.total_lines,
            "totalBytes": self.total_bytes,
            "outputLines": self.output_lines,
            "outputBytes": self.output_bytes,
            "lastLinePartial": self.last_line_partial,
            "firstLineExceedsLimit": false,
            "maxLines": BASH_MAX_LINES,
            "maxBytes": BASH_MAX_BYTES,
        })
    }
}

/// Rolling capture of the combined stdout/stderr stream. Mirrors every chunk to a
/// `pi-bash-*.log` temp file and keeps only the last 50KB+1 bytes in memory: the display
/// can only ever reference the last 50KB of the content (the +1 keeps the last 50KB of an
/// oversized final line even when the content ends with a newline), so memory stays
/// bounded no matter how much the command prints.
struct BashCapture {
    tail: Vec<u8>,
    /// The window cut landed mid-line, so the tail's first line is a fragment whose true
    /// size cannot fit in any remainder (window arithmetic), and the upstream backward
    /// loop breaks on it.
    front_partial: bool,
    total_bytes: u64,
    newlines: u64,
    last_line_bytes: u64,
    ends_with_nl: bool,
    path: PathBuf,
    file: Option<std::fs::File>,
    /// finish() ran: the log is either removed (untruncated) or
    /// intentionally kept for `fullOutputPath` (truncated). Only a
    /// capture dropped without finish() (cancelled run) is a leak.
    finished: bool,
}

impl Drop for BashCapture {
    fn drop(&mut self) {
        // WP-1009 (WP-906 #5): a cancelled bash run drops the capture
        // without finish() — remove the temp log instead of leaking it.
        if !self.finished {
            drop(self.file.take());
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl BashCapture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("pi-bash-{}.log", uuid::Uuid::new_v4()));
        // WP-906: the log can hold echoed secrets — owner-only even though
        // it lives in the shared temp dir (File::create defaults to 0644).
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .ok()
        };
        #[cfg(not(unix))]
        let file = std::fs::File::create(&path).ok();
        Self {
            tail: Vec::new(),
            front_partial: false,
            total_bytes: 0,
            newlines: 0,
            last_line_bytes: 0,
            ends_with_nl: false,
            path,
            file,
            finished: false,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total_bytes += chunk.len() as u64;
        if let Some(last) = chunk.iter().rposition(|b| *b == b'\n') {
            self.last_line_bytes = (chunk.len() - last - 1) as u64;
        } else {
            self.last_line_bytes += chunk.len() as u64;
        }
        self.newlines += chunk.iter().filter(|b| **b == b'\n').count() as u64;
        self.ends_with_nl = chunk.last() == Some(&b'\n');
        // shortcut: blocking write per chunk keeps the pump simple; bash output is usually
        // small and the 10MB test streams 8KB chunks.
        if let Some(f) = &mut self.file {
            let _ = f.write_all(chunk);
        }
        self.tail.extend(chunk);
        let limit = BASH_MAX_BYTES + 1;
        if self.tail.len() > limit {
            let cut = self.tail.len() - limit;
            self.front_partial = self.tail[cut - 1] != b'\n';
            self.tail.drain(0..cut);
        }
    }

    /// Finalize: drop the temp file when nothing was truncated, otherwise build the
    /// tail truncation result (upstream `truncateTail` over the rolling window).
    fn finish(mut self) -> (String, Option<TailTruncation>) {
        self.finished = true;
        let total_lines = if self.total_bytes == 0 {
            0
        } else {
            (self.newlines + u64::from(!self.ends_with_nl)) as usize
        };
        let raw = std::mem::take(&mut self.tail);
        let content = String::from_utf8_lossy(&raw).into_owned();
        if total_lines <= BASH_MAX_LINES && self.total_bytes <= BASH_MAX_BYTES as u64 {
            drop(self.file.take());
            let _ = std::fs::remove_file(&self.path);
            return (content, None);
        }
        let mut t = truncate_tail_capture(
            &raw,
            self.front_partial,
            total_lines,
            self.total_bytes,
            self.last_line_bytes,
        );
        t.full_output_path = self.path.clone();
        (t.content.clone(), Some(t))
    }
}

/// Upstream `truncateTail` mirrored: work backwards from the end, add complete lines while
/// they fit in 50KB, stop at 2000 lines; an oversized final line takes its last 50KB as a
/// partial first line. Runs over the rolling window (last 50KB+1 bytes), which provably
/// contains every line the display can reference.
fn truncate_tail_capture(
    raw: &[u8],
    front_partial: bool,
    total_lines: usize,
    total_bytes: u64,
    last_line_bytes: u64,
) -> TailTruncation {
    let max_bytes = BASH_MAX_BYTES;
    let mut truncated_by = "lines";
    let mut last_line_partial = false;
    let (out, output_lines, output_bytes) = if last_line_bytes as usize > max_bytes {
        // Edge case: the final line alone exceeds the byte limit — show the end of the line.
        let line = if raw.last() == Some(&b'\n') {
            &raw[..raw.len() - 1]
        } else {
            raw
        };
        let mut start = line.len().saturating_sub(max_bytes);
        // Land on a UTF-8 character boundary (upstream truncateStringToBytesFromEnd).
        while start < line.len() && (line[start] & 0xc0) == 0x80 {
            start += 1;
        }
        let s = String::from_utf8_lossy(&line[start..]).into_owned();
        let len = s.len();
        truncated_by = "bytes";
        last_line_partial = true;
        (s, 1, len)
    } else {
        let text = String::from_utf8_lossy(raw);
        let mut lines: Vec<&str> = text.split('\n').collect();
        if text.ends_with('\n') {
            lines.pop();
        }
        let mut arr: Vec<&str> = Vec::new();
        let mut bytes = 0usize;
        for idx in (0..lines.len()).rev() {
            if arr.len() >= BASH_MAX_LINES {
                break;
            }
            if idx == 0 && front_partial {
                truncated_by = "bytes";
                break;
            }
            let line = lines[idx];
            let lb = line.len() + if arr.is_empty() { 0 } else { 1 };
            if bytes + lb > max_bytes {
                truncated_by = "bytes";
                break;
            }
            arr.insert(0, line);
            bytes += lb;
        }
        if arr.len() >= BASH_MAX_LINES && bytes <= max_bytes {
            truncated_by = "lines";
        }
        let joined = arr.join("\n");
        let len = joined.len();
        (joined, arr.len(), len)
    };
    TailTruncation {
        content: out,
        truncated_by,
        total_lines,
        total_bytes,
        output_lines,
        output_bytes,
        last_line_partial,
        last_line_bytes,
        full_output_path: PathBuf::new(),
    }
}

/// Read both pipes until EOF, feeding chunks to the capture in arrival order (upstream
/// merges both streams into one accumulator — no `[stderr]` block). `biased` mirrors
/// libuv's handle order: when both pipes are ready at once, stdout is drained first.
async fn pump_child(child: &mut Child, capture: &mut BashCapture) -> Option<ExitStatus> {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut sbuf = [0u8; 8192];
    let mut ebuf = [0u8; 8192];
    let mut s_done = stdout.is_none();
    let mut e_done = stderr.is_none();
    while !s_done || !e_done {
        tokio::select! {
            biased;
            r = stdout.as_mut().unwrap().read(&mut sbuf), if !s_done => match r {
                Ok(0) | Err(_) => s_done = true,
                Ok(n) => capture.feed(&sbuf[..n]),
            },
            r = stderr.as_mut().unwrap().read(&mut ebuf), if !e_done => match r {
                Ok(0) | Err(_) => e_done = true,
                Ok(n) => capture.feed(&ebuf[..n]),
            },
        }
    }
    child.wait().await.ok()
}

async fn bash(input: &Value, env: &BashEnv) -> ExecResult {
    let Some(command) = input.get("command").and_then(Value::as_str) else {
        return ExecResult::err("bash: missing string field `command`".into());
    };
    // Upstream `resolveTimeoutMs`: shared by bash/powershell (identical
    // validation messages — both use the bash input schema).
    let timeout = match parse_shell_timeout(input) {
        Ok(t) => t,
        Err(r) => return r,
    };
    // E5S21: settings `shellPath` wins; else the platform default —
    // WP-1008: on Windows the default `bash` on PATH is the WSL launcher
    // (System32\bash.exe), which exits 1 without an installed distro —
    // prefer Git Bash, the POSIX shell that is actually there.
    let bash_prog: std::path::PathBuf = match &env.shell_path {
        Some(p) if !p.is_empty() => std::path::PathBuf::from(p),
        _ => {
            if cfg!(windows) {
                let git_bash = std::path::Path::new(r"C:\Program Files\Git\bin\bash.exe");
                if git_bash.is_file() {
                    git_bash.to_path_buf()
                } else {
                    std::path::PathBuf::from("bash")
                }
            } else {
                std::path::PathBuf::from("bash")
            }
        }
    };
    // Upstream parity (core/tools/bash.ts): the shell child gets ignored
    // stdin ("ignore") and windowsHide — on Windows the inherited stdin is
    // the RPC client pipe in rpc mode, which made Git Bash hang; and a
    // stdin-reading command would swallow protocol bytes on any platform.
    let mut cmd = Command::new(bash_prog);
    cmd.arg("-c").arg(command);
    // E5S21: the PI_* session env (upstream bash.ts resolveSpawnContext).
    apply_session_env(&mut cmd, env);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    run_shell(
        &mut cmd,
        if cfg!(windows) {
            "bash: failed to start — no POSIX shell found (the bash tool needs Git for Windows or a WSL distribution on Windows)"
        } else {
            "bash: failed to start"
        },
        timeout,
    )
    .await
}

/// E5S17 (bug round 4, Windows deep fix): the shell-tool watchdog checks the
/// child-done flag this often — the tick bounds both the deadline precision
/// and the watchdog thread's lifetime after the call settles.
const SHELL_WATCHDOG_TICK: std::time::Duration = std::time::Duration::from_millis(20);

/// E5S17 (bug round 4, Windows deep fix): the watchdog's kill — a spawned
/// helper process, so no libc/nix/windows-sys dependency. Windows: `taskkill
/// /F /T` — the TREE kill is essential: Git Bash's children inherit the
/// stdout/stderr pipe write ends, and killing only the direct child leaves
/// them holding the pipes open (no EOF → `pump_child` would block forever).
/// Unix: `kill -9 <pid>` — the direct child (the tokio timer is the primary
/// mechanism on Unix; the watchdog is the backstop there). Errors are
/// ignored: the child may have exited (or the helper is missing) — the call
/// is a timeout either way.
fn watchdog_kill(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let pid = pid.to_string();
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", pid.as_str()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let pid = pid.to_string();
        let _ = std::process::Command::new("kill")
            .args(["-9", pid.as_str()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// E5S4: the shared shell execution (upstream `createShellToolDefinition`
/// execute tail, bash + powershell): spawn with ignored stdin, the
/// tail-truncating capture, the optional timeout, the "(no output)"
/// placeholder, the truncation notices, the upstream details keys
/// (output/truncated/exit_code/wall_time_seconds) and the exit-code error
/// text. `spawn_error` is the message when the child cannot start.
async fn run_shell(
    cmd: &mut Command,
    spawn_error: &str,
    timeout: Option<(f64, std::time::Duration)>,
) -> ExecResult {
    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return ExecResult::err(spawn_error.to_string());
    };
    let wall_start = std::time::Instant::now();
    let mut capture = BashCapture::new();
    let (status, timed_out) = match timeout {
        None => (pump_child(&mut child, &mut capture).await, false),
        Some((_, dur)) => {
            // E5S17 (bug round 4, Windows deep fix): the OS-level watchdog.
            // The tokio timer below does NOT fire on Windows while the
            // call's child-pipe I/O is in flight (the runtime timer does not
            // advance — and neither, as bug round 3's e2e showed, are task
            // wakes), so a nested codemode call ran its child to completion.
            // The watchdog is a plain std::thread — independent of the
            // runtime: at `dur` it raises `fired` BEFORE killing the child by
            // PID (helper process — no libc dependency), so `run_shell` sees
            // the flag when the kill's pipe-EOF unblocks `pump_child`. The
            // `child_done` flag (set when the pump returns) is checked every
            // tick: the watchdog never kills a completed child — never a
            // reused PID (the check-to-kill window is microseconds; the
            // child is alive for the whole deadline by then). The tokio timer
            // stays as the fast path wherever it fires (Unix): it kills +
            // abandons the pump, as before.
            let fired = Arc::new(AtomicBool::new(false));
            let child_done = Arc::new(AtomicBool::new(false));
            if let Some(pid) = child.id() {
                let fired = Arc::clone(&fired);
                let child_done = Arc::clone(&child_done);
                std::thread::spawn(move || {
                    let start = std::time::Instant::now();
                    loop {
                        if child_done.load(Ordering::SeqCst) {
                            return; // settled first — never kill a reused PID
                        }
                        if start.elapsed() >= dur {
                            fired.store(true, Ordering::SeqCst);
                            watchdog_kill(pid);
                            return;
                        }
                        std::thread::sleep(SHELL_WATCHDOG_TICK);
                    }
                });
            }
            let pumped = tokio::time::timeout(dur, pump_child(&mut child, &mut capture)).await;
            // The child is done (completed, killed, or abandoned): the
            // watchdog must not kill its PID any more.
            child_done.store(true, Ordering::SeqCst);
            match pumped {
                // The pump completed: on Windows that is the watchdog's kill
                // (tree-killed → pipe EOF) — the `fired` flag says it was a
                // timeout; elsewhere a natural completion.
                Ok(s) => (s, fired.load(Ordering::SeqCst)),
                // The tokio timer fired first (the Unix fast path): kill +
                // abandon the pump, as before the watchdog.
                Err(_) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    (None, true)
                }
            }
        }
    };
    let (content, trunc) = capture.finish();
    // Upstream: the "(no output)" placeholder is only applied on non-error paths
    // (formatOutput's default emptyText); error paths pass "".
    let mut text = if content.is_empty() && !timed_out {
        "(no output)".to_string()
    } else {
        content
    };
    if let Some(t) = &trunc {
        let start_line = t.total_lines - t.output_lines + 1;
        let end_line = t.total_lines;
        if t.last_line_partial {
            text.push_str(&format!(
                "\n\n[Showing last {} of line {end_line} (line is {}). Full output: {}]",
                format_size(t.output_bytes),
                format_size(t.last_line_bytes as usize),
                t.full_output_path.display()
            ));
        } else if t.truncated_by == "lines" {
            text.push_str(&format!(
                "\n\n[Showing lines {start_line}-{end_line} of {end_line}. Full output: {}]",
                t.full_output_path.display()
            ));
        } else {
            text.push_str(&format!("\n\n[Showing lines {start_line}-{end_line} of {end_line} ({} limit). Full output: {}]", format_size(BASH_MAX_BYTES), t.full_output_path.display()));
        }
    }
    let mut details = json!({});
    if let Some(t) = &trunc {
        details["truncation"] = json!(t.to_json());
        details["fullOutputPath"] = json!(t.full_output_path.to_string_lossy());
    }
    if timed_out {
        let secs = timeout.map(|(t, _)| t.to_string()).unwrap_or_default();
        let status = format!("Command timed out after {secs} seconds");
        let full = if text.is_empty() {
            status
        } else {
            format!("{text}\n\n{status}")
        };
        return ExecResult {
            content: json!([{"type":"text","text":full}]),
            details,
            is_error: true,
            terminate: false,
        };
    }
    let code = match status {
        Some(s) => {
            // Unix: a signal-killed child has no exit code — the upstream
            // bash-tool convention is 128+signal. Windows children always
            // carry a code, so the fallback there is just a generic 1.
            #[cfg(unix)]
            {
                s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0))
            }
            #[cfg(not(unix))]
            {
                s.code().unwrap_or(1)
            }
        }
        None => 1,
    };
    // WP-802: the upstream bash `structuredContent` (also the stored
    // `details` — the pi truncation keys extend it only when truncated).
    details["output"] = json!(text.clone());
    details["truncated"] = json!(trunc.is_some());
    details["exit_code"] = json!(code);
    details["wall_time_seconds"] = json!(wall_start.elapsed().as_secs_f64());
    if code == 0 {
        ExecResult {
            content: json!([{"type":"text","text":text}]),
            details,
            is_error: false,
            terminate: false,
        }
    } else {
        let full = format!("{text}\n\nCommand exited with code {code}");
        // The wire `output` carries the exact returned text (note included).
        details["output"] = json!(full.clone());
        ExecResult {
            content: json!([{"type":"text","text":full}]),
            details,
            is_error: true,
            terminate: false,
        }
    }
}

/// Upstream `resolveTimeoutMs`: finite positive seconds, max 2^31-1 ms
/// (JS prints the maximum as 2147483.647). Shared by bash/powershell.
fn parse_shell_timeout(input: &Value) -> Result<Option<(f64, std::time::Duration)>, ExecResult> {
    match input.get("timeout") {
        None => Ok(None),
        Some(v) => {
            let t = match v.as_f64() {
                Some(t) if t.is_finite() && t > 0.0 => t,
                _ => {
                    return Err(ExecResult::err(
                        "Invalid timeout: must be a finite number of seconds".into(),
                    ))
                }
            };
            if t * 1000.0 > 2_147_483_647.0 {
                return Err(ExecResult::err(
                    "Invalid timeout: maximum is 2147483.647 seconds".into(),
                ));
            }
            Ok(Some((t, std::time::Duration::from_secs_f64(t))))
        }
    }
}

// --- E5S4: the remaining upstream built-ins (core/tools/{grep,find,ls,powershell}.ts, pinned commit). ---
/// Upstream `truncate.ts`: max chars per grep match line.
const GREP_MAX_LINE_LENGTH: usize = 500;

/// Upstream `truncateLine`: at most `max` chars, `... [truncated]` suffix.
/// (Rust chars, not JS UTF-16 units — the surrogate-pair edge of
/// `sliceHead` is unreachable in the difference: a cut inside a surrogate
/// pair is a cut inside one Rust char, which we never do.)
fn truncate_line_chars(line: &str, max: usize) -> (String, bool) {
    if line.chars().count() <= max {
        (line.to_string(), false)
    } else {
        (
            format!(
                "{}... [truncated]",
                line.chars().take(max).collect::<String>()
            ),
            true,
        )
    }
}

/// Inverse of `b64` (rg's `--json` emits non-UTF-8 path/line data as
/// base64 `bytes`). Standard alphabet, `=` padding, no line breaks.
pub(crate) fn b64_decode(s: &str) -> Vec<u8> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits = 0;
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        let Some(v) = val(c) else {
            continue;
        };
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    out
}

/// Decode an rg `--json` text field (`{text}` or base64 `{bytes}`).
fn decode_rg_text(v: Option<&Value>) -> String {
    match v {
        Some(o) => {
            if let Some(t) = o.get("text").and_then(Value::as_str) {
                return t.to_string();
            }
            if let Some(b) = o.get("bytes").and_then(Value::as_str) {
                return String::from_utf8_lossy(&b64_decode(b)).into_owned();
            }
            String::new()
        }
        None => String::new(),
    }
}

/// Upstream grep: local ripgrep (`rg --no-config --json ...`), matches with
/// file:line, context lines, the 100-match limit with its trailing-context
/// window, 500-char line truncation, the 50KB byte cap.
/// Divergence: no `ensureTool` auto-download — `rg` must be on PATH (the
/// spawn failure surfaces as `Failed to run ripgrep: ...`); the output is
/// sorted by (path, line) — rg's event order is the directory-walk order,
/// which is OS-dependent (upstream streams the events as they arrive).
async fn grep_tool(input: &Value) -> ExecResult {
    let Some(pattern) = input.get("pattern").and_then(Value::as_str) else {
        return ExecResult::err("grep: missing string field `pattern`".into());
    };
    let search_path = resolve_read_path(input.get("path").and_then(Value::as_str).unwrap_or("."));
    let glob = input.get("glob").and_then(Value::as_str);
    let ignore_case = input
        .get("ignoreCase")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let literal = input
        .get("literal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Upstream clamps to MAX_SAFE_INTEGER (here i64 max — String() would
    // never yield exponent notation).
    let context_value = input
        .get("context")
        .and_then(Value::as_u64)
        .filter(|c| *c > 0)
        .unwrap_or(0)
        .min(i64::MAX as u64);
    let effective_limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|l| l.max(1))
        .unwrap_or(100);

    let is_directory = match std::fs::metadata(&search_path) {
        Ok(md) => md.is_dir(),
        Err(_) => return ExecResult::err(format!("Path not found: {}", search_path.display())),
    };
    // Upstream `formatPath`: directory search → path relative to the search
    // root (posix separators); single-file search → the basename.
    let format_path = |file: &str| -> String {
        if is_directory {
            let resolved = search_path.join(file);
            if let Ok(rel) = resolved.strip_prefix(&search_path) {
                if !rel.as_os_str().is_empty() && !rel.starts_with("..") {
                    return rel.to_string_lossy().replace('\\', "/");
                }
            }
        }
        Path::new(file)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| file.to_string())
    };

    // Upstream: rg never matches a leading "./" ("./src/*.ts" finds nothing),
    // so drop it; "!" negates (kept).
    let glob_arg = glob.map(|g| {
        let (neg, rest) = match g.strip_prefix('!') {
            Some(r) => (true, r),
            None => (false, g),
        };
        let mut rest = rest;
        while let Some(r2) = rest.strip_prefix("./") {
            rest = r2;
        }
        if neg {
            format!("!{rest}")
        } else {
            rest.to_string()
        }
    });
    let mut args: Vec<String> = vec![
        "--no-config".into(),
        "--json".into(),
        "--line-number".into(),
        "--color=never".into(),
        "--hidden".into(),
    ];
    if ignore_case {
        args.push("--ignore-case".into());
    }
    if literal {
        args.push("--fixed-strings".into());
    }
    if let Some(g) = &glob_arg {
        args.push("--glob".into());
        args.push(g.clone());
    }
    if context_value > 0 {
        args.push("--context".into());
        args.push(context_value.to_string());
    }
    // Upstream: rg roots --glob at its own cwd, so a directory search runs
    // inside searchPath (searching "." — a symlinked searchPath would not
    // lie under the glob root otherwise).
    args.push("--".into());
    args.push(pattern.to_string());
    args.push(if is_directory {
        ".".to_string()
    } else {
        search_path.to_string_lossy().into_owned()
    });

    let mut cmd = Command::new("rg");
    cmd.args(&args);
    if is_directory {
        cmd.current_dir(&search_path);
    }
    let mut child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return ExecResult::err(format!("Failed to run ripgrep: {e}")),
    };
    let mut stderr = String::new();
    let stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    use tokio::io::AsyncBufReadExt;
    let mut lines = stdout.lines();

    // Rows are (path, line, formatted) — sorted before render: rg's event
    // order is the directory-walk order (OS-dependent — the Windows runner
    // interleaves files differently). Deterministic (path, line) order is
    // a documented divergence; upstream streams the events as they arrive.
    let output_rows: Vec<(String, u64, String)> = Vec::new();
    let output_bytes: u64 = 0;
    let output_line_count: usize = 0;
    let mut match_count: u64 = 0;
    let mut match_limit_reached = false;
    let lines_truncated = false;
    let last_file: Option<String> = None;
    let mut limit_hit = false;
    let mut trailing_context_end: u64 = 0;
    let mut done = false;
    // Upstream `pushLine`: one output row (match or context), byte-budgeted.
    let push_line =
        |file: &str,
         line_number: u64,
         line_text: &str,
         is_match: bool,
         state: &mut (Vec<(String, u64, String)>, u64, usize, bool, Option<String>)| {
            let (rows, bytes, count, ltr, last) = state;
            *last = Some(file.to_string());
            let rel = format_path(file);
            // Strip only the line terminator: a lone CR inside a line is content.
            let sanitized = line_text
                .strip_suffix("\r\n")
                .or_else(|| line_text.strip_suffix('\n'))
                .or_else(|| line_text.strip_suffix('\r'))
                .unwrap_or(line_text);
            let (truncated_text, was) = truncate_line_chars(sanitized, GREP_MAX_LINE_LENGTH);
            if was {
                *ltr = true;
            }
            let out_line = if is_match {
                format!("{rel}:{line_number}: {truncated_text}")
            } else {
                format!("{rel}-{line_number}- {truncated_text}")
            };
            let out_line_len = out_line.len() as u64;
            // Byte truncation below drops everything past the cap, so keep
            // counting but stop storing (upstream).
            if bytes.saturating_sub(1) <= DEFAULT_MAX_BYTES as u64 {
                rows.push((rel, line_number, out_line));
            }
            *bytes += out_line_len + 1;
            *count += 1;
        };
    let mut state: (Vec<(String, u64, String)>, u64, usize, bool, Option<String>) = (
        output_rows,
        output_bytes,
        output_line_count,
        lines_truncated,
        last_file,
    );
    while !done {
        let Ok(Some(line)) = lines.next_line().await else {
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let etype = event.get("type").and_then(Value::as_str);
        let is_match = etype == Some("match");
        if !is_match && etype != Some("context") {
            continue;
        }
        let data = event.get("data");
        let file_path = decode_rg_text(data.and_then(|d| d.get("path")));
        let line_number = data
            .and_then(|d| d.get("line_number"))
            .and_then(Value::as_u64);
        if file_path.is_empty() || line_number.is_none() {
            continue;
        }
        let line_number = line_number.unwrap();
        let line_text = decode_rg_text(data.and_then(|d| d.get("lines")));
        if !limit_hit {
            push_line(&file_path, line_number, &line_text, is_match, &mut state);
            if is_match {
                match_count += 1;
                if match_count >= effective_limit {
                    limit_hit = true;
                    trailing_context_end = line_number.saturating_add(context_value);
                }
            }
            continue;
        }
        let in_window =
            state.4.as_deref() == Some(file_path.as_str()) && line_number <= trailing_context_end;
        // A match inside the last match's trailing context is shown as context.
        if in_window {
            push_line(&file_path, line_number, &line_text, false, &mut state);
        }
        // Only another match proves that the limit cut results off.
        if is_match {
            match_limit_reached = true;
        }
        if match_limit_reached && !(in_window && line_number < trailing_context_end) {
            done = true;
            let _ = child.start_kill();
        }
    }
    let status = child.wait().await.ok();
    if let Some(mut err) = child.stderr.take() {
        use tokio::io::AsyncReadExt;
        let mut err_bytes = Vec::new();
        let _ = err.read_to_end(&mut err_bytes).await;
        stderr = String::from_utf8_lossy(&err_bytes).into_owned();
    }
    let (mut output_rows, output_bytes, output_line_count, lines_truncated, _) = state;
    // Deterministic order: (path, line) — rg's event order is the
    // directory-walk order (OS-dependent).
    output_rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let output_lines: Vec<String> = output_rows.into_iter().map(|(_, _, l)| l).collect();
    let code = status.and_then(|s| s.code()).unwrap_or(1);
    if !done && !(0..=1).contains(&code) {
        let msg = stderr.trim();
        return ExecResult::err(if msg.is_empty() {
            format!("ripgrep exited with code {code}")
        } else {
            msg.to_string()
        });
    }
    if match_count == 0 {
        return ExecResult::text("No matches found".to_string());
    }
    let raw = output_lines.join("\n");
    // Upstream: head truncation (maxLines: Infinity — the 2000-line default
    // is effectively never the binding limit here; the byte cap decides).
    let t = truncate_head(&raw);
    let mut details = json!({});
    let mut notices: Vec<String> = Vec::new();
    if match_limit_reached {
        notices.push(format!(
            "{effective_limit} matches limit reached. Use limit={} for more, or refine pattern",
            effective_limit.saturating_mul(2)
        ));
        details["matchLimitReached"] = json!(effective_limit);
    }
    if t.truncated {
        notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        let mut truncation = truncation_details(&t)["truncation"].clone();
        // Upstream: the totals count the lines/bytes past the byte cap that
        // were counted but not stored.
        truncation["totalLines"] = json!(output_line_count);
        truncation["totalBytes"] = json!(output_bytes.saturating_sub(1));
        details["truncation"] = truncation;
    }
    if lines_truncated {
        notices.push(format!(
            "Some lines truncated to {GREP_MAX_LINE_LENGTH} chars. Use read tool to see full lines"
        ));
        details["linesTruncated"] = json!(true);
    }
    let mut output = t.content;
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    ExecResult {
        content: json!([{"type":"text","text":output}]),
        details,
        is_error: false,
        terminate: false,
    }
}

/// Upstream `find`: local fd (`fd --color=never --hidden ...`), glob
/// basename or (with a "/") full-path patterns, fd's smart case, the 1000
/// result limit (one past the limit proves "more"), the 50KB byte cap.
/// Divergences: no `ensureTool` auto-download (`fd` must be on PATH), and
/// no Windows `minimatch` fallback for old fd's `--full-path` bug (the CI
/// fd is current; shortcut: re-add if an old-fd Windows environment
/// appears).
async fn find_tool(input: &Value) -> ExecResult {
    let Some(pattern) = input.get("pattern").and_then(Value::as_str) else {
        return ExecResult::err("find: missing string field `pattern`".into());
    };
    let search_path = resolve_read_path(input.get("path").and_then(Value::as_str).unwrap_or("."));
    let effective_limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|l| l.max(1))
        .unwrap_or(1000);
    if !search_path.exists() {
        return ExecResult::err(format!("Path not found: {}", search_path.display()));
    }
    // Upstream: fd normally ignores .gitignore outside git repos — keep
    // --no-require-git there; inside repos use fd's default git-aware
    // behavior (parent .gitignore rules stop at nested repo boundaries).
    let mut inside_git_repo = false;
    let mut current = search_path.clone();
    loop {
        if current.join(".git").exists() {
            inside_git_repo = true;
            break;
        }
        match current.parent() {
            Some(p) if p != &current => current = p.to_path_buf(),
            _ => break,
        }
    }
    // Upstream: fd's full paths never contain "/./" — drop a leading "./".
    let effective_pattern = pattern.trim_start_matches("./");
    let is_path_pattern = effective_pattern.contains('/');
    // fd's smart case: an all-lowercase pattern matches case-insensitively.
    let ignore_case = effective_pattern == effective_pattern.to_lowercase();
    let is_relative_path_pattern = is_path_pattern && !Path::new(effective_pattern).is_absolute();
    let mut args: Vec<String> = vec!["--color=never".into(), "--hidden".into()];
    if !inside_git_repo {
        args.push("--no-require-git".into());
    }
    // Upstream: one result past the limit tells "exactly N matches" apart
    // from "more than N".
    args.push("--glob".into());
    args.push("--max-results".into());
    args.push((effective_limit + 1).to_string());
    let mut effective_pattern = effective_pattern.to_string();
    if is_path_pattern {
        args.push("--full-path".into());
    }
    if is_relative_path_pattern {
        // fd matches the absolute path — prefix the glob-escaped search
        // path (smart case is decided by the user's pattern, set explicitly).
        let escaped_root = search_path
            .to_string_lossy()
            .trim_end_matches('/')
            .chars()
            .map(|c| match c {
                '\\' | '*' | '?' | '[' | ']' | '{' | '}' => format!("\\{c}"),
                other => other.to_string(),
            })
            .collect::<String>();
        effective_pattern = format!("{escaped_root}/{effective_pattern}");
        if ignore_case {
            args.push("--ignore-case".into());
        }
    }
    args.push("--".into());
    args.push(effective_pattern);
    args.push(search_path.to_string_lossy().into_owned());

    let mut child = match Command::new("fd")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return ExecResult::err(format!("Failed to run fd: {e}")),
    };
    let mut stderr = String::new();
    let stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    use tokio::io::AsyncBufReadExt;
    let mut lines = stdout.lines();
    let mut stored: Vec<String> = Vec::new();
    let mut result_count: u64 = 0;
    let mut output_bytes: u64 = 0;
    let mut result_limit_reached = false;
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        // Upstream `relativizeFindResultPath`: relative to the search root,
        // posix separators, a trailing separator preserved.
        let had_trailing = line.ends_with('/') || line.ends_with('\\');
        let rel = Path::new(&line)
            .strip_prefix(&search_path)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| line.replace('\\', "/"));
        let result = if had_trailing && !rel.ends_with('/') {
            format!("{rel}/")
        } else {
            rel
        };
        if result_count == effective_limit {
            result_limit_reached = true;
            let _ = child.start_kill();
            break;
        }
        result_count += 1;
        if output_bytes.saturating_sub(1) <= DEFAULT_MAX_BYTES as u64 {
            stored.push(result.clone());
        }
        // Each result counted with a trailing newline (upstream).
        output_bytes += result.len() as u64 + 1;
    }
    if let Some(mut err) = child.stderr.take() {
        use tokio::io::AsyncReadExt;
        let mut err_bytes = Vec::new();
        let _ = err.read_to_end(&mut err_bytes).await;
        stderr = String::from_utf8_lossy(&err_bytes).into_owned();
    }
    let status = child.wait().await.ok();
    let code = status.and_then(|s| s.code()).unwrap_or(1);
    if code != 0 && result_count == 0 {
        let msg = stderr.trim();
        return ExecResult::err(if msg.is_empty() {
            format!("fd exited with code {code}")
        } else {
            msg.to_string()
        });
    }
    if result_count == 0 {
        return ExecResult::text("No files found matching pattern".to_string());
    }
    let raw = stored.join("\n");
    let t = truncate_head(&raw);
    let mut details = json!({});
    let mut notices: Vec<String> = Vec::new();
    if result_limit_reached {
        notices.push(format!(
            "{effective_limit} results limit reached. Use limit={} for more, or refine pattern",
            effective_limit.saturating_mul(2)
        ));
        details["resultLimitReached"] = json!(effective_limit);
    }
    if t.truncated {
        notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        details["truncation"] = truncation_details(&t)["truncation"].clone();
    }
    let mut output = t.content;
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    ExecResult {
        content: json!([{"type":"text","text":output}]),
        details,
        is_error: false,
        terminate: false,
    }
}

/// Upstream `ls`: sorted (case-insensitive) entry names with a `/` suffix
/// for directories, dotfiles included, the 500-entry limit and the 50KB
/// byte cap. Entries that cannot be stat'd are skipped.
fn ls_tool(input: &Value) -> ExecResult {
    let dir_path = resolve_read_path(input.get("path").and_then(Value::as_str).unwrap_or("."));
    let effective_limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|l| l.max(1))
        .unwrap_or(500) as usize;
    if !dir_path.exists() {
        return ExecResult::err(format!("Path not found: {}", dir_path.display()));
    }
    let Ok(md) = std::fs::metadata(&dir_path) else {
        return ExecResult::err(format!("Path not found: {}", dir_path.display()));
    };
    if !md.is_dir() {
        return ExecResult::err(format!("Not a directory: {}", dir_path.display()));
    }
    let entries = match std::fs::read_dir(&dir_path) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<Vec<_>>(),
        Err(e) => return ExecResult::err(format!("Cannot read directory: {e}")),
    };
    // Upstream: case-insensitive alphabetical sort (localeCompare on the
    // lowercased name — codepoint order on lowercased ASCII).
    let mut entries = entries;
    entries.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
    let mut results: Vec<String> = Vec::new();
    let mut entry_limit_reached = false;
    for entry in &entries {
        if results.len() >= effective_limit {
            entry_limit_reached = true;
            break;
        }
        let full = dir_path.join(entry);
        let Ok(entry_md) = std::fs::metadata(&full) else {
            continue; // skip entries we cannot stat
        };
        let suffix = if entry_md.is_dir() { "/" } else { "" };
        results.push(format!("{entry}{suffix}"));
    }
    if results.is_empty() {
        return ExecResult::text("(empty directory)".to_string());
    }
    let raw = results.join("\n");
    let t = truncate_head(&raw);
    let mut details = json!({});
    let mut notices: Vec<String> = Vec::new();
    if entry_limit_reached {
        notices.push(format!(
            "{effective_limit} entries limit reached. Use limit={} for more",
            effective_limit.saturating_mul(2)
        ));
        details["entryLimitReached"] = json!(effective_limit);
    }
    if t.truncated {
        notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        details["truncation"] = truncation_details(&t)["truncation"].clone();
    }
    let mut output = t.content;
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    ExecResult {
        content: json!([{"type":"text","text":output}]),
        details,
        is_error: false,
        terminate: false,
    }
}

/// Upstream `powershell`: the bash input schema run through
/// `pwsh`/`powershell` with a UTF-8 output prefix and (Windows PowerShell
/// 5.1 only) the exit-code suffix. Same capture/truncation/exit semantics
/// as `bash` via `run_shell`.
async fn powershell(input: &Value) -> ExecResult {
    let Some(command) = input.get("command").and_then(Value::as_str) else {
        return ExecResult::err("powershell: missing string field `command`".into());
    };
    let timeout = match parse_shell_timeout(input) {
        Ok(t) => t,
        Err(r) => return r,
    };
    #[cfg(not(windows))]
    {
        let _ = (command, timeout);
        return ExecResult::err("The powershell tool is only available on Windows.".into());
    }
    #[cfg(windows)]
    {
        let Some(shell) = find_powershell() else {
            return ExecResult::err(
                "No PowerShell executable found. Install PowerShell or add powershell.exe/pwsh.exe to PATH.".into(),
            );
        };
        // Upstream: a final backtick would continue the user's last line
        // into the suffix, so leave such commands unchanged.
        let is_ws5 = shell
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.eq_ignore_ascii_case("powershell.exe"))
            .unwrap_or(false);
        let suffix = if is_ws5 && !command.ends_with('`') {
            "\n;\nif ($?) { exit 0 }\nif (($LASTEXITCODE -eq 0) -and (\"$($Error[0].FullyQualifiedErrorId)\" -like \"NativeCommandError*\")) { exit 0 }\nexit 1"
        } else {
            ""
        };
        let full = format!(
            "try {{ [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 }} catch {{}}\n{command}{suffix}"
        );
        let mut cmd = Command::new(shell);
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
        ]);
        cmd.arg(full);
        run_shell(&mut cmd, "powershell: failed to start", timeout).await
    }
}

/// PATH lookup (upstream `findExecutableOnPath`).
#[cfg(windows)]
fn find_on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Upstream `getPowerShellConfig`: prefer PowerShell 7 (`pwsh.exe`) when
/// available, then Windows PowerShell 5.1.
#[cfg(windows)]
fn find_powershell() -> Option<PathBuf> {
    if let Some(p) = find_on_path("pwsh.exe") {
        return Some(p);
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        let p7 = Path::new(&pf).join(r"PowerShell\7\pwsh.exe");
        if p7.is_file() {
            return Some(p7);
        }
    }
    if let Some(p) = find_on_path("powershell.exe") {
        return Some(p);
    }
    if let Some(sr) = std::env::var_os("SystemRoot") {
        let p5 = Path::new(&sr).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        if p5.is_file() {
            return Some(p5);
        }
    }
    None
}

/// MIME detection by magic bytes (mirrors the M4 `--image` detection in cli.rs: png/jpeg/gif/webp).
fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() > 7 && bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.len() > 2 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() > 3 && &bytes[..4] == b"GIF8" {
        Some("image/gif")
    } else if bytes.len() > 11 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(T[(b0 >> 2) as usize] as char);
        out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[(((b1 & 15) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(b2 & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Upstream `formatSize`: whole bytes below 1KB, one decimal beyond.
fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{}KB", to_fixed_1(bytes as f64 / 1024.0))
    } else {
        format!("{}MB", to_fixed_1(bytes as f64 / 1048576.0))
    }
}

/// JS `toFixed(1)`: ties round to the larger digit (1.25 → "1.3"; Rust's `{:.1}` would say "1.2").
fn to_fixed_1(x: f64) -> String {
    let n = (x * 10.0 + 0.5).floor() as i64;
    format!("{}.{}", n / 10, n % 10)
}

struct Truncation {
    content: String,
    truncated: bool,
    truncated_by: Option<&'static str>,
    total_lines: usize,
    total_bytes: usize,
    output_lines: usize,
    output_bytes: usize,
    first_line_exceeds_limit: bool,
}

/// Upstream `truncateHead`: keep whole leading lines under both caps; a first line alone over the
/// byte cap is reported via `first_line_exceeds_limit` with empty content.
fn truncate_head(content: &str) -> Truncation {
    let max_lines = DEFAULT_MAX_LINES;
    let max_bytes = DEFAULT_MAX_BYTES;
    let total_bytes = content.len();
    let lines: Vec<&str> = content.split('\n').collect();
    // Upstream `splitLinesForCounting`: split on \n, drop the trailing empty line.
    let total_lines = if content.ends_with('\n') {
        lines.len() - 1
    } else {
        lines.len()
    };
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return Truncation {
            content: content.to_string(),
            truncated: false,
            truncated_by: None,
            total_lines,
            total_bytes,
            output_lines: total_lines,
            output_bytes: total_bytes,
            first_line_exceeds_limit: false,
        };
    }
    if lines[0].len() > max_bytes {
        return Truncation {
            content: String::new(),
            truncated: true,
            truncated_by: Some("bytes"),
            total_lines,
            total_bytes,
            output_lines: 0,
            output_bytes: 0,
            first_line_exceeds_limit: true,
        };
    }
    let mut out: Vec<&str> = Vec::new();
    let mut out_bytes = 0;
    let mut truncated_by = "lines";
    // Upstream loops over the *counted* lines (trailing empty line already dropped).
    for (i, line) in lines.iter().take(total_lines.min(max_lines)).enumerate() {
        let line_bytes = line.len() + if i > 0 { 1 } else { 0 }; // +1 for the newline
        if out_bytes + line_bytes > max_bytes {
            truncated_by = "bytes";
            break;
        }
        out.push(line);
        out_bytes += line_bytes;
    }
    if out.len() >= max_lines && out_bytes <= max_bytes {
        truncated_by = "lines";
    }
    let text = out.join("\n");
    Truncation {
        content: text.clone(),
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines: out.len(),
        output_bytes: text.len(),
        first_line_exceeds_limit: false,
    }
}

/// `details` for a truncated read: upstream's `TruncationResult` under the `truncation` key
/// (same fields and values; serde_json orders the object's keys itself).
fn truncation_details(t: &Truncation) -> Value {
    json!({
        "truncation": {
            "content": t.content,
            "truncated": t.truncated,
            "truncatedBy": t.truncated_by,
            "totalLines": t.total_lines,
            "totalBytes": t.total_bytes,
            "outputLines": t.output_lines,
            "outputBytes": t.output_bytes,
            "lastLinePartial": false,
            "firstLineExceedsLimit": t.first_line_exceeds_limit,
            "maxLines": DEFAULT_MAX_LINES,
            "maxBytes": DEFAULT_MAX_BYTES,
        }
    })
}

/// Upstream `resolveReadPathAsync`, without the macOS screenshot-Unicode fallbacks: strip a
/// leading `@`, expand a leading `~/`, resolve relative paths against the cwd.
fn resolve_read_path(path: &str) -> PathBuf {
    let p = path.strip_prefix('@').unwrap_or(path);
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return Path::new(&home).join(rest);
        }
    }
    let p = Path::new(p);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    }
}

/// Shape a `std::fs` failure like the Node.js `error.message` the upstream tool rejects with
/// (the agent loop surfaces `error.message` verbatim as the tool result text).
fn node_fs_error(e: &std::io::Error, op: &str, path: &Path) -> String {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => format!(
            "ENOENT: no such file or directory, {op} '{}'",
            path.display()
        ),
        ErrorKind::PermissionDenied => {
            format!("EACCES: permission denied, {op} '{}'", path.display())
        }
        // Reachable from `write` (target is a directory); read() handles its EISDIR explicitly.
        ErrorKind::IsADirectory => format!(
            "EISDIR: illegal operation on a directory, {op} '{}'",
            path.display()
        ),
        _ => e.to_string(),
    }
}

/// Index clamping of `Array.prototype.slice`: truncate toward zero, negatives relative to length.
fn js_slice_bound(x: f64, len: usize) -> usize {
    let v = x.trunc();
    let len = len as f64;
    let r = if v < 0.0 {
        (len + v).max(0.0)
    } else {
        v.min(len)
    };
    r as usize
}

fn read(input: &Value) -> ExecResult {
    let Some(path) = input.get("path").and_then(Value::as_str) else {
        return ExecResult::err("read: missing string field `path`".into());
    };
    let abs = resolve_read_path(path);
    // Upstream checks readability first (fs.access R_OK); a directory is readable but the
    // subsequent open fails with EISDIR.
    match std::fs::metadata(&abs) {
        Err(e) => return ExecResult::err(node_fs_error(&e, "access", &abs)),
        Ok(md) if md.is_dir() => {
            return ExecResult::err(format!(
                "EISDIR: illegal operation on a directory, open '{}'",
                abs.display()
            ));
        }
        Ok(_) => {}
    }
    let mut file = match std::fs::File::open(&abs) {
        Ok(f) => f,
        Err(e) => return ExecResult::err(node_fs_error(&e, "access", &abs)),
    };
    let mut bytes = Vec::new();
    if let Err(e) = std::io::Read::read_to_end(&mut file, &mut bytes) {
        return ExecResult::err(node_fs_error(&e, "open", &abs));
    }
    // Image: upstream returns a text note plus an image block; the block's data/mimeType/note
    // travel in `details` (ExecResult content stays text-only; WP-408 consumes the shape).
    if let Some(mime) = detect_image_mime(&bytes) {
        let note = format!("Read image file [{mime}]");
        return ExecResult {
            content: json!([{ "type": "text", "text": note.clone() }]),
            details: json!({ "type": "image", "data": b64(&bytes), "mimeType": mime, "note": note }),
            is_error: false,
            terminate: false,
        };
    }
    // Text: upstream's whole-file algorithm (read.ts `selectLinesFromBuffer` + `truncateHead`).
    // Invalid UTF-8 decodes lossy, like `Buffer.toString("utf-8")`.
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let all_lines: Vec<&str> = text.split('\n').collect();
    let total_file_lines = all_lines.len();
    let offset = input.get("offset").and_then(Value::as_f64);
    let limit = input.get("limit").and_then(Value::as_f64);
    // 1-based offset → 0-based line: `offset ? Math.max(0, offset - 1) : 0`.
    let start_line = match offset {
        Some(o) if o != 0.0 => (o - 1.0).max(0.0),
        _ => 0.0,
    };
    let start_line_display = start_line + 1.0;
    if start_line >= total_file_lines as f64 {
        // Only reachable with a truthy offset (everything else starts at line 0 of a non-empty array).
        let shown = offset.expect("start_line >= total_file_lines implies a truthy offset");
        return ExecResult::err(format!(
            "Offset {shown} is beyond end of file ({total_file_lines} lines total)"
        ));
    }
    // `allLines.slice(startLine, endLine)` with JS index clamping.
    let end_line = limit
        .map(|l| (start_line + l).min(total_file_lines as f64))
        .unwrap_or(total_file_lines as f64);
    let s = js_slice_bound(start_line, total_file_lines);
    let e = js_slice_bound(end_line, total_file_lines);
    let trunc = truncate_head(&all_lines[s..e].join("\n"));
    // A user-specified limit is honored before the caps; remaining lines earn a notice.
    let user_limited_lines =
        limit.map(|l| (start_line + l).min(total_file_lines as f64) - start_line);
    let (output_text, details) = if trunc.first_line_exceeds_limit {
        let first_line_size = format_size(all_lines[s].len());
        let t = format!(
			"[Line {start_line_display} is {first_line_size}, exceeds {} limit. Use bash: sed -n '{start_line_display}p' {path} | head -c {DEFAULT_MAX_BYTES}]",
			format_size(DEFAULT_MAX_BYTES)
		);
        (t, truncation_details(&trunc))
    } else if trunc.truncated {
        let end_line_display = start_line_display + trunc.output_lines as f64 - 1.0;
        let next_offset = end_line_display + 1.0;
        let mut t = trunc.content.clone();
        let notice = if trunc.truncated_by == Some("lines") {
            format!(
				"\n\n[Showing lines {start_line_display}-{end_line_display} of {total_file_lines}. Use offset={next_offset} to continue.]"
			)
        } else {
            format!(
				"\n\n[Showing lines {start_line_display}-{end_line_display} of {total_file_lines} ({} limit). Use offset={next_offset} to continue.]",
				format_size(DEFAULT_MAX_BYTES)
			)
        };
        t.push_str(&notice);
        (t, truncation_details(&trunc))
    } else {
        match user_limited_lines {
            Some(ull) if start_line + ull < total_file_lines as f64 => {
                let remaining = total_file_lines as f64 - (start_line + ull);
                let next_offset = start_line + ull + 1.0;
                (
                    format!(
					"{}\n\n[{remaining} more lines in file. Use offset={next_offset} to continue.]",
					trunc.content
				),
                    json!({}),
                )
            }
            _ => (trunc.content, json!({})),
        }
    };
    ExecResult {
        content: json!([{ "type": "text", "text": output_text }]),
        details,
        is_error: false,
        terminate: false,
    }
}

/// Upstream `write` (write.ts): resolve the path like the read tool, `mkdir` the parent dir
/// (recursive), `writeFile` the content, and echo the *raw input* path in the success text.
/// Failures surface as Node-shaped `error.message`s (op words: `mkdir` for the parent dir,
/// `open` for the file write — Node's writeFile reports under `open`).
fn write(input: &Value) -> ExecResult {
    let (Some(path), Some(content)) = (
        input.get("path").and_then(Value::as_str),
        input.get("content").and_then(Value::as_str),
    ) else {
        return ExecResult::err("write: needs string fields `path` and `content`".into());
    };
    let abs = resolve_read_path(path);
    if let Some(dir) = abs.parent().filter(|d| !d.as_os_str().is_empty()) {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return ExecResult::err(node_fs_error(&e, "mkdir", dir));
        }
    }
    match std::fs::write(&abs, content) {
        Ok(()) => ExecResult::text(format!("Successfully wrote to {path}")),
        Err(e) => ExecResult::err(node_fs_error(&e, "open", &abs)),
    }
}

/// Upstream `prepareEditArguments`: some models send `edits` as a JSON string or a single
/// edit object, or keep the legacy top-level `oldText`/`newText` pair. All fold into the
/// `edits` array. `None` means `validateEditInput` would reject: no non-array or an
/// empty array.
fn prepare_edit_edits(input: &Value) -> Option<Vec<Value>> {
    fn is_single_edit(v: &Value) -> bool {
        v.is_object()
            && v.get("oldText").is_some_and(Value::is_string)
            && v.get("newText").is_some_and(Value::is_string)
    }
    let mut edits = input.get("edits").cloned().unwrap_or(Value::Null);
    if let Some(s) = edits.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Value>(s) {
            if parsed.is_array() || is_single_edit(&parsed) {
                edits = if parsed.is_array() {
                    parsed
                } else {
                    json!([parsed])
                };
            }
        }
    }
    if is_single_edit(&edits) {
        edits = json!([edits]);
    }
    if let (Some(old_text), Some(new_text)) = (
        input.get("oldText").and_then(Value::as_str),
        input.get("newText").and_then(Value::as_str),
    ) {
        let mut arr = edits.as_array().cloned().unwrap_or_default();
        arr.push(json!({"oldText": old_text, "newText": new_text}));
        edits = Value::Array(arr);
    }
    let arr = edits.as_array()?;
    (!arr.is_empty()).then(|| arr.clone())
}

/// Upstream `fs.access(R_OK|W_OK)` failure message: `Could not edit file: {path}. Error
/// code: {code}.` (the raw input path; uncoded errors surface as `Error: {message}`).
fn edit_access_error(e: &std::io::Error, path: &str) -> String {
    use std::io::ErrorKind;
    let message = match e.kind() {
        ErrorKind::NotFound => "Error code: ENOENT".to_string(),
        ErrorKind::PermissionDenied => "Error code: EACCES".to_string(),
        ErrorKind::IsADirectory => "Error code: EISDIR".to_string(),
        _ => format!("Error: {e}"),
    };
    format!("Could not edit file: {path}. {message}.")
}

/// Upstream `edit` (edit.ts): access → read → BOM strip → LF-normalize → apply edits
/// (all against the original content) → diff before the write → splice into the original
/// line endings → write. Result text echoes the raw input path; `details` is upstream's
/// `EditToolDetails` {diff, patch, firstChangedLine}.
fn edit(input: &Value) -> ExecResult {
    let Some(path) = input.get("path").and_then(Value::as_str) else {
        return ExecResult::err("edit: missing string field `path`".into());
    };
    let Some(edits_raw) = prepare_edit_edits(input) else {
        return ExecResult::err(
            "Edit tool input is invalid. edits must contain at least one replacement.".into(),
        );
    };
    let mut edits: Vec<(String, String)> = Vec::with_capacity(edits_raw.len());
    for (i, e) in edits_raw.iter().enumerate() {
        let (Some(old_text), Some(new_text)) = (
            e.get("oldText").and_then(Value::as_str),
            e.get("newText").and_then(Value::as_str),
        ) else {
            return ExecResult::err(format!(
                "edit: edits[{i}] needs string fields `oldText` and `newText`"
            ));
        };
        edits.push((old_text.to_string(), new_text.to_string()));
    }
    let abs = resolve_read_path(path);
    // Upstream checks R_OK|W_OK before reading; the write probe below covers W_OK so a
    // read-only file rejects with the same wrapped message before anything is read.
    let mut file = match std::fs::File::open(&abs) {
        Ok(f) => f,
        Err(e) => return ExecResult::err(edit_access_error(&e, path)),
    };
    let mut bytes = Vec::new();
    if let Err(e) = std::io::Read::read_to_end(&mut file, &mut bytes) {
        return ExecResult::err(node_fs_error(&e, "read", &abs));
    }
    if let Err(e) = std::fs::OpenOptions::new().write(true).open(&abs) {
        return ExecResult::err(edit_access_error(&e, path));
    }
    // Upstream buffer.toString("utf-8"); invalid bytes decode lossy, like the read tool.
    let raw_content = String::from_utf8_lossy(&bytes).into_owned();
    // Strip BOM before matching: the model will not include an invisible BOM in oldText.
    let (bom, content) = edit_diff::split_bom(&raw_content);
    let normalized_content = edit_diff::normalize_to_lf(content);
    let applied =
        match edit_diff::apply_edits_to_normalized_content(&normalized_content, &edits, path) {
            Ok(a) => a,
            Err(msg) => return ExecResult::err(msg),
        };
    // Diff before writing, so diff computation cannot fail after the write.
    let diff_out = edit_diff::generate_edit_diff(path, &applied.base_content, &applied.new_content);
    // Splice into the original text, so untouched lines keep their line endings. Without any CR
    // the original is the normalized text, and the normalized result is already final.
    let final_content = if content == normalized_content {
        format!("{bom}{}", applied.new_content)
    } else {
        format!(
            "{bom}{}",
            edit_diff::apply_replacements_to_original(content, &applied.replacements)
        )
    };
    if let Err(e) = std::fs::write(&abs, &final_content) {
        return ExecResult::err(node_fs_error(&e, "open", &abs));
    }
    let mut details = json!({"diff": diff_out.diff, "patch": diff_out.patch});
    if let Some(line) = diff_out.first_changed_line {
        details["firstChangedLine"] = json!(line);
    }
    ExecResult {
        content: json!([{"type":"text","text":format!("Successfully replaced {} block(s) in {path}.", edits.len())}]),
        details,
        is_error: false,
        terminate: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // Same minimal PNG the cli.rs attachment tests use (magic + a few extra bytes).
    const PNG: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("pi-rust-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    async fn read_tool(input: Value) -> ExecResult {
        execute("read", &input).await
    }

    async fn write_tool(input: Value) -> ExecResult {
        execute("write", &input).await
    }

    async fn edit_tool(input: Value) -> ExecResult {
        execute("edit", &input).await
    }

    async fn bash_tool(input: Value) -> ExecResult {
        execute("bash", &input).await
    }

    /// E5S21 (upstream bash.ts resolveSpawnContext): the shell child gets
    /// the CURRENT session's PI_* vars — and only them: inherited parent
    /// values are deleted first (a nested pi must not leak the parent's
    /// session), and absent values are absent. POSIX-shell only: BSD
    /// `printenv` (macOS) takes a single name, so the assertions read the
    /// shell variables the env vars are visible as.
    #[tokio::test]
    async fn e5s21_bash_session_env_injection_and_parent_stripping() {
        // Parent-process pollution that must NOT reach the child:
        std::env::set_var("PI_SESSION_ID", "parent-session");
        std::env::set_var("PI_MODEL", "parent-model");
        // The current session's values:
        let env = BashEnv {
            session_id: Some("child-session".into()),
            session_file: Some("/tmp/s.jsonl".into()),
            provider: Some("openai".into()),
            model: Some("gpt-5".into()),
            reasoning_level: Some("high".into()),
            ..Default::default()
        };
        let r = execute_env(
            "bash",
            &json!({"command":"echo \"$PI_SESSION_ID|$PI_SESSION_FILE|$PI_PROVIDER|$PI_MODEL|$PI_REASONING_LEVEL\""}),
            &env,
        )
        .await;
        assert_eq!(
            text(&r).trim(),
            "child-session|/tmp/s.jsonl|openai|gpt-5|high"
        );

        // Default env: the inherited markers are stripped (absent).
        let r = execute_env(
            "bash",
            &json!({"command":"if [ -z \"$PI_SESSION_ID\" ] && [ -z \"$PI_MODEL\" ]; then echo NONE; else echo SET; fi"}),
            &BashEnv::default(),
        )
        .await;
        assert_eq!(text(&r).trim(), "NONE");

        // Partial env: only the set values appear.
        let env2 = BashEnv {
            provider: Some("p".into()),
            ..Default::default()
        };
        let r = execute_env("bash", &json!({"command":"echo [${PI_PROVIDER:-}]"}), &env2).await;
        assert_eq!(text(&r).trim(), "[p]");
        std::env::remove_var("PI_SESSION_ID");
        std::env::remove_var("PI_MODEL");
    }

    fn text(r: &ExecResult) -> String {
        r.content[0]
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    #[tokio::test]
    async fn read_small_file_exact_output() {
        let dir = tmpdir();
        let p = dir.join("small.txt");
        std::fs::write(&p, "alpha\nbeta\ngamma").unwrap();
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "alpha\nbeta\ngamma");
        assert_eq!(r.details, json!({}));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_preserves_trailing_newline() {
        let dir = tmpdir();
        let p = dir.join("trail.txt");
        std::fs::write(&p, "alpha\nbeta\n").unwrap();
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert_eq!(text(&r), "alpha\nbeta\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_empty_file_yields_empty_text() {
        let dir = tmpdir();
        let p = dir.join("empty.txt");
        std::fs::write(&p, "").unwrap();
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "");
        assert_eq!(r.details, json!({}));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_truncates_at_2000_lines_golden() {
        let dir = tmpdir();
        let p = dir.join("lines.txt");
        let all: String = (0..2001)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&p, &all).unwrap();
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert!(!r.is_error);
        let body: String = (0..2000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let expected =
            format!("{body}\n\n[Showing lines 1-2000 of 2001. Use offset=2001 to continue.]");
        assert_eq!(text(&r), expected);
        let t = &r.details["truncation"];
        assert_eq!(t["content"], json!(body));
        assert_eq!(t["truncated"], json!(true));
        assert_eq!(t["truncatedBy"], json!("lines"));
        assert_eq!(t["totalLines"], json!(2001));
        assert_eq!(t["totalBytes"], json!(18899));
        assert_eq!(t["outputLines"], json!(2000));
        assert_eq!(t["outputBytes"], json!(18889));
        assert_eq!(t["lastLinePartial"], json!(false));
        assert_eq!(t["firstLineExceedsLimit"], json!(false));
        assert_eq!(t["maxLines"], json!(2000));
        assert_eq!(t["maxBytes"], json!(51200));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_truncates_at_50kb_golden() {
        let dir = tmpdir();
        let p = dir.join("kb.txt");
        // Mirrors upstream's `FIFTY_KB_OF_LINES`: 511 lines of 99 'y' plus one 100-'y' line
        // (the appended 'y' extends the last line) + trailing newline = exactly 50KB + 1 byte.
        let body = format!(
            "{}\n{}",
            vec!["y".repeat(99); 511].join("\n"),
            "y".repeat(100)
        );
        let big = body.clone() + "\n";
        assert_eq!(big.len(), 51201);
        std::fs::write(&p, &big).unwrap();
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert!(!r.is_error);
        // 50KB + 1 byte: truncated, yet every line fits, so upstream's truncateHead
        // reports truncatedBy "lines" and the notice carries no byte-limit clause.
        let expected =
            format!("{body}\n\n[Showing lines 1-512 of 513. Use offset=513 to continue.]");
        assert_eq!(text(&r), expected);
        let t = &r.details["truncation"];
        assert_eq!(t["content"], json!(body));
        assert_eq!(t["truncatedBy"], json!("lines"));
        assert_eq!(t["totalLines"], json!(512));
        assert_eq!(t["totalBytes"], json!(51201));
        assert_eq!(t["outputLines"], json!(512));
        assert_eq!(t["outputBytes"], json!(51200));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_truncates_by_bytes_midfile_golden() {
        let dir = tmpdir();
        let p = dir.join("z.txt");
        // 1000 lines of 60 'z' (60999 bytes): the byte cap breaks mid-file, so the
        // notice carries the "(50.0KB limit)" clause.
        let z60 = "z".repeat(60);
        let full = vec![z60.clone(); 1000].join("\n");
        std::fs::write(&p, &full).unwrap();
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert!(!r.is_error);
        let body = vec![z60; 839].join("\n");
        let expected = format!(
            "{body}\n\n[Showing lines 1-839 of 1000 (50.0KB limit). Use offset=840 to continue.]"
        );
        assert_eq!(text(&r), expected);
        let t = &r.details["truncation"];
        assert_eq!(t["content"], json!(body));
        assert_eq!(t["truncatedBy"], json!("bytes"));
        assert_eq!(t["totalLines"], json!(1000));
        assert_eq!(t["totalBytes"], json!(60999));
        assert_eq!(t["outputLines"], json!(839));
        assert_eq!(t["outputBytes"], json!(51178));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_first_line_over_byte_limit_golden() {
        let dir = tmpdir();
        let p = dir.join("bigline.txt");
        // 25601 'é' = 51202 UTF-8 bytes: the first line alone exceeds the 50KB limit.
        let first = "é".repeat(25601);
        std::fs::write(&p, format!("{first}\nsecond")).unwrap();
        let path = p.display().to_string();
        let r = read_tool(json!({"path": path})).await;
        assert!(!r.is_error);
        let expected = format!("[Line 1 is 50.0KB, exceeds 50.0KB limit. Use bash: sed -n '1p' {path} | head -c 51200]");
        assert_eq!(text(&r), expected);
        let t = &r.details["truncation"];
        assert_eq!(t["content"], json!(""));
        assert_eq!(t["truncatedBy"], json!("bytes"));
        assert_eq!(t["firstLineExceedsLimit"], json!(true));
        assert_eq!(t["totalLines"], json!(2));
        assert_eq!(t["totalBytes"], json!(51209));
        assert_eq!(t["outputLines"], json!(0));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_offset_limit_range_remaining_notice() {
        let dir = tmpdir();
        let p = dir.join("five.txt");
        std::fs::write(&p, "one\ntwo\nthree\nfour\nfive").unwrap();
        let r = read_tool(json!({"path": p.display().to_string(), "offset": 2, "limit": 2})).await;
        assert!(!r.is_error);
        assert_eq!(
            text(&r),
            "two\nthree\n\n[2 more lines in file. Use offset=4 to continue.]"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_offset_limit_exact_end_no_notice() {
        let dir = tmpdir();
        let p = dir.join("five.txt");
        std::fs::write(&p, "one\ntwo\nthree\nfour\nfive").unwrap();
        let r = read_tool(json!({"path": p.display().to_string(), "offset": 5, "limit": 1})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "five");
        assert_eq!(r.details, json!({}));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_offset_beyond_end_upstream_error() {
        let dir = tmpdir();
        let p = dir.join("three.txt");
        std::fs::write(&p, "a\nb\nc").unwrap();
        let r = read_tool(json!({"path": p.display().to_string(), "offset": 10})).await;
        assert!(r.is_error);
        assert_eq!(text(&r), "Offset 10 is beyond end of file (3 lines total)");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_missing_file_upstream_error() {
        let dir = tmpdir();
        let p = dir.join("nope.txt");
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert!(r.is_error);
        assert_eq!(
            text(&r),
            format!(
                "ENOENT: no such file or directory, access '{}'",
                p.display()
            )
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_directory_upstream_error() {
        let dir = tmpdir();
        let r = read_tool(json!({"path": dir.display().to_string()})).await;
        assert!(r.is_error);
        assert_eq!(
            text(&r),
            format!(
                "EISDIR: illegal operation on a directory, open '{}'",
                dir.display()
            )
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_unreadable_file_upstream_error() {
        // root bypasses file permissions; nothing to assert there.
        let is_root = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0");
        if is_root {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tmpdir();
            let p = dir.join("secret.txt");
            std::fs::write(&p, "top secret").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o0)).unwrap();
            let r = read_tool(json!({"path": p.display().to_string()})).await;
            assert!(r.is_error);
            assert_eq!(
                text(&r),
                format!("EACCES: permission denied, access '{}'", p.display())
            );
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[tokio::test]
    async fn read_png_image_shape() {
        let dir = tmpdir();
        let p = dir.join("shot.png");
        std::fs::write(&p, PNG).unwrap();
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "Read image file [image/png]");
        assert_eq!(r.details["type"], json!("image"));
        assert_eq!(r.details["data"], json!("iVBORw0KGgoBAgM="));
        assert_eq!(r.details["mimeType"], json!("image/png"));
        assert_eq!(r.details["note"], json!("Read image file [image/png]"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_invalid_utf8_decodes_lossy() {
        // Upstream has no binary rejection path: Buffer.toString("utf-8") replaces
        // invalid bytes with U+FFFD and the file is served as text.
        let dir = tmpdir();
        let p = dir.join("bin.dat");
        std::fs::write(&p, [0x61, 0xFF, 0xFE, 0x62, 0x0A]).unwrap();
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "a\u{FFFD}\u{FFFD}b\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_offset_zero_and_negative_read_from_start() {
        let dir = tmpdir();
        let p = dir.join("three.txt");
        std::fs::write(&p, "one\ntwo\nthree").unwrap();
        for offset in [0, -3] {
            let r = read_tool(json!({"path": p.display().to_string(), "offset": offset})).await;
            assert!(!r.is_error);
            assert_eq!(text(&r), "one\ntwo\nthree", "offset {offset}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_limit_zero_yields_remaining_notice() {
        let dir = tmpdir();
        let p = dir.join("three.txt");
        std::fs::write(&p, "one\ntwo\nthree").unwrap();
        let r = read_tool(json!({"path": p.display().to_string(), "limit": 0})).await;
        assert!(!r.is_error);
        assert_eq!(
            text(&r),
            "\n\n[3 more lines in file. Use offset=1 to continue.]"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn read_crlf_and_bom_preserved() {
        let dir = tmpdir();
        let p = dir.join("crlf.txt");
        std::fs::write(&p, "\u{FEFF}alpha\r\nbeta\r\n").unwrap();
        let r = read_tool(json!({"path": p.display().to_string()})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "\u{FEFF}alpha\r\nbeta\r\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn write_creates_file_exact_upstream_result() {
        let dir = tmpdir();
        let p = dir.join("new.txt");
        let r = write_tool(json!({"path": p.display().to_string(), "content": "hello"})).await;
        assert!(!r.is_error);
        // Upstream (write.ts): `Successfully wrote to ${path}` — the raw input path, and
        // `details: undefined` ({} here, the codebase convention for an empty details object).
        assert_eq!(text(&r), format!("Successfully wrote to {}", p.display()));
        assert_eq!(r.details, json!({}));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "hello");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn write_overwrites_existing_file() {
        let dir = tmpdir();
        let p = dir.join("old.txt");
        std::fs::write(&p, "old content").unwrap();
        let r = write_tool(json!({"path": p.display().to_string(), "content": "new"})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), format!("Successfully wrote to {}", p.display()));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn write_creates_nested_parent_dirs() {
        let dir = tmpdir();
        let p = dir.join("a").join("b").join("c").join("deep.txt");
        let r =
            write_tool(json!({"path": p.display().to_string(), "content": "Nested content"})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), format!("Successfully wrote to {}", p.display()));
        assert!(p.parent().unwrap().is_dir());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "Nested content");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn write_at_prefix_stripped_input_path_echoed() {
        let dir = tmpdir();
        let p = dir.join("at.txt");
        let raw = format!("@{}", p.display());
        let r = write_tool(json!({"path": raw.clone(), "content": "x"})).await;
        assert!(!r.is_error);
        // The @-prefix is stripped for the filesystem op, but the result echoes the raw input.
        assert_eq!(text(&r), format!("Successfully wrote to {raw}"));
        assert!(p.exists());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "x");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn write_to_directory_eisdir_upstream_error() {
        let dir = tmpdir();
        let r = write_tool(json!({"path": dir.display().to_string(), "content": "x"})).await;
        assert!(r.is_error);
        // WP-1008: libuv maps a write-open on a directory to EISDIR on unix
        // and EACCES on windows — both are the correct rejection.
        let expected = if cfg!(windows) {
            format!("EACCES: permission denied, open '{}'", dir.display())
        } else {
            format!(
                "EISDIR: illegal operation on a directory, open '{}'",
                dir.display()
            )
        };
        assert_eq!(text(&r), expected);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn write_read_only_target_eacces_upstream_error() {
        // root bypasses file permissions; nothing to assert there.
        let is_root = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0");
        if is_root {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tmpdir();
            let p = dir.join("blocked.txt");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let r = write_tool(json!({"path": p.display().to_string(), "content": "x"})).await;
            assert!(r.is_error);
            // Node's writeFile error message (op word "open"), resolved to the absolute path.
            assert_eq!(
                text(&r),
                format!("EACCES: permission denied, open '{}'", p.display())
            );
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[tokio::test]
    async fn write_missing_fields_preserved_v0_error() {
        // PRESERVE: the field-validation message predates WP-502 and must not change.
        let dir = tmpdir();
        let p = dir.join("fields.txt");
        let r = write_tool(json!({"path": p.display().to_string()})).await;
        assert!(r.is_error);
        assert_eq!(text(&r), "write: needs string fields `path` and `content`");
        assert!(!p.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // ---- WP-503: edit tool, mirroring the pinned upstream behavior table ----

    #[tokio::test]
    async fn edit_unique_single_exact_result_and_file() {
        let dir = tmpdir();
        let p = dir.join("edit-test.txt");
        std::fs::write(&p, "Hello, world!").unwrap();
        let path = p.display().to_string();
        let r =
            edit_tool(json!({"path": path, "edits": [{"oldText": "world", "newText": "testing"}]}))
                .await;
        assert!(!r.is_error);
        assert_eq!(
            text(&r),
            format!("Successfully replaced 1 block(s) in {path}.")
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "Hello, testing!");
        // Upstream EditToolDetails: {diff, patch, firstChangedLine}.
        let diff = r.details["diff"]
            .as_str()
            .expect("details.diff is a string");
        assert!(diff.contains("testing"));
        let patch = r.details["patch"]
            .as_str()
            .expect("details.patch is a string");
        assert!(patch.contains("--- ") && patch.contains("+++ ") && patch.contains("@@"));
        assert!(patch.contains("-Hello, world!") && patch.contains("+Hello, testing!"));
        assert_eq!(r.details["firstChangedLine"], json!(1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_no_match_exact_error_file_unchanged() {
        let dir = tmpdir();
        let p = dir.join("edit-test.txt");
        std::fs::write(&p, "Hello, world!").unwrap();
        let path = p.display().to_string();
        let r = edit_tool(
            json!({"path": path, "edits": [{"oldText": "nonexistent", "newText": "testing"}]}),
        )
        .await;
        assert!(r.is_error);
        assert_eq!(
			text(&r),
			format!("Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines.")
		);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "Hello, world!");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_missing_file_enoent_wrapped() {
        let dir = tmpdir();
        let p = dir.join("missing.txt");
        let path = p.display().to_string();
        let r =
            edit_tool(json!({"path": path, "edits": [{"oldText": "hello", "newText": "world"}]}))
                .await;
        assert!(r.is_error);
        assert_eq!(
            text(&r),
            format!("Could not edit file: {path}. Error code: ENOENT.")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_ambiguous_single_exact_error() {
        let dir = tmpdir();
        let p = dir.join("edit-test.txt");
        std::fs::write(&p, "foo foo foo").unwrap();
        let path = p.display().to_string();
        let r =
            edit_tool(json!({"path": path, "edits": [{"oldText": "foo", "newText": "bar"}]})).await;
        assert!(r.is_error);
        assert_eq!(
			text(&r),
			format!("Found 3 occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique.")
		);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_multi_disjoint_regions_one_call() {
        let dir = tmpdir();
        let p = dir.join("edit-multi.txt");
        std::fs::write(&p, "alpha\nbeta\ngamma\ndelta\n").unwrap();
        let path = p.display().to_string();
        let r = edit_tool(json!({
			"path": path,
			"edits": [{"oldText": "alpha\n", "newText": "ALPHA\n"}, {"oldText": "gamma\n", "newText": "GAMMA\n"}]
		})).await;
        assert!(!r.is_error);
        assert_eq!(
            text(&r),
            format!("Successfully replaced 2 block(s) in {path}.")
        );
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "ALPHA\nbeta\nGAMMA\ndelta\n"
        );
        let diff = r.details["diff"].as_str().unwrap();
        assert!(diff.contains("ALPHA") && diff.contains("GAMMA"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_multi_matched_against_original_not_incremental() {
        let dir = tmpdir();
        let p = dir.join("edit-multi-original.txt");
        std::fs::write(&p, "foo\nbar\nbaz\n").unwrap();
        let r = edit_tool(json!({
			"path": p.display().to_string(),
			"edits": [{"oldText": "foo\n", "newText": "foo bar\n"}, {"oldText": "bar\n", "newText": "BAR\n"}]
		})).await;
        assert!(!r.is_error);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "foo bar\nBAR\nbaz\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_empty_edits_exact_error() {
        let dir = tmpdir();
        let p = dir.join("edit-empty.txt");
        std::fs::write(&p, "hello\nworld\n").unwrap();
        let r = edit_tool(json!({"path": p.display().to_string(), "edits": []})).await;
        assert!(r.is_error);
        assert_eq!(
            text(&r),
            "Edit tool input is invalid. edits must contain at least one replacement."
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_overlapping_regions_exact_error_file_unchanged() {
        let dir = tmpdir();
        let p = dir.join("edit-overlap.txt");
        std::fs::write(&p, "one\ntwo\nthree\n").unwrap();
        let path = p.display().to_string();
        let r = edit_tool(json!({
			"path": path,
			"edits": [{"oldText": "one\ntwo\n", "newText": "ONE\nTWO\n"}, {"oldText": "two\nthree\n", "newText": "TWO\nTHREE\n"}]
		})).await;
        assert!(r.is_error);
        assert_eq!(
			text(&r),
			format!("edits[0] and edits[1] overlap in {path}. Merge them into one edit or target disjoint regions.")
		);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "one\ntwo\nthree\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_no_partial_apply_when_one_edit_fails() {
        let dir = tmpdir();
        let p = dir.join("edit-no-partial.txt");
        let original = "alpha\nbeta\ngamma\n";
        std::fs::write(&p, original).unwrap();
        let path = p.display().to_string();
        let r = edit_tool(json!({
			"path": path,
			"edits": [{"oldText": "alpha\n", "newText": "ALPHA\n"}, {"oldText": "missing\n", "newText": "MISSING\n"}]
		})).await;
        assert!(r.is_error);
        assert_eq!(
			text(&r),
			format!("Could not find edits[1] in {path}. The oldText must match exactly including all whitespace and newlines.")
		);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_read_only_file_eacces_wrapped() {
        let is_root = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0");
        if is_root {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tmpdir();
            let p = dir.join("edit-readonly.txt");
            std::fs::write(&p, "hello\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
            let path = p.display().to_string();
            let r = edit_tool(
                json!({"path": path, "edits": [{"oldText": "hello", "newText": "world"}]}),
            )
            .await;
            assert!(r.is_error);
            assert_eq!(
                text(&r),
                format!("Could not edit file: {path}. Error code: EACCES.")
            );
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "hello\n");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[tokio::test]
    async fn edit_crlf_line_endings_preserved() {
        let dir = tmpdir();
        let p = dir.join("crlf-preserve.txt");
        std::fs::write(&p, "first\r\nsecond\r\nthird\r\n").unwrap();
        let r = edit_tool(json!({"path": p.display().to_string(), "edits": [{"oldText": "second\n", "newText": "REPLACED\n"}]})).await;
        assert!(!r.is_error);
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "first\r\nREPLACED\r\nthird\r\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_lf_line_endings_preserved() {
        let dir = tmpdir();
        let p = dir.join("lf-preserve.txt");
        std::fs::write(&p, "first\nsecond\nthird\n").unwrap();
        let r = edit_tool(json!({"path": p.display().to_string(), "edits": [{"oldText": "second\n", "newText": "REPLACED\n"}]})).await;
        assert!(!r.is_error);
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "first\nREPLACED\nthird\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_duplicate_across_crlf_lf_variants() {
        let dir = tmpdir();
        let p = dir.join("mixed-endings.txt");
        std::fs::write(&p, "hello\r\nworld\r\n---\r\nhello\nworld\n").unwrap();
        let path = p.display().to_string();
        let r = edit_tool(json!({"path": path, "edits": [{"oldText": "hello\nworld\n", "newText": "replaced\n"}]})).await;
        assert!(r.is_error);
        assert_eq!(
			text(&r),
			format!("Found 2 occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique.")
		);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_bom_preserved() {
        let dir = tmpdir();
        let p = dir.join("bom-test.txt");
        std::fs::write(&p, "\u{FEFF}first\r\nsecond\r\nthird\r\n").unwrap();
        let r = edit_tool(json!({"path": p.display().to_string(), "edits": [{"oldText": "second\n", "newText": "REPLACED\n"}]})).await;
        assert!(!r.is_error);
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "\u{FEFF}first\r\nREPLACED\r\nthird\r\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_bom_and_crlf_in_multi_edit_mode() {
        let dir = tmpdir();
        let p = dir.join("bom-crlf-multi.txt");
        std::fs::write(&p, "\u{FEFF}first\r\nsecond\r\nthird\r\nfourth\r\n").unwrap();
        let r = edit_tool(json!({
			"path": p.display().to_string(),
			"edits": [{"oldText": "second\n", "newText": "SECOND\n"}, {"oldText": "fourth\n", "newText": "FOURTH\n"}]
		})).await;
        assert!(!r.is_error);
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "\u{FEFF}first\r\nSECOND\r\nthird\r\nFOURTH\r\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_inserted_lines_get_crlf_in_crlf_file() {
        let dir = tmpdir();
        let p = dir.join("crlf-bytes.txt");
        std::fs::write(&p, "first\r\nsecond\r\nthird").unwrap();
        let r = edit_tool(json!({"path": p.display().to_string(), "edits": [{"oldText": "second\nthird", "newText": "2a\r\n2b\nthird!"}]})).await;
        assert!(!r.is_error);
        assert_eq!(std::fs::read(&p).unwrap(), b"first\r\n2a\r\n2b\r\nthird!");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_inserted_lines_get_lf_in_lf_file() {
        let dir = tmpdir();
        let p = dir.join("lf-bytes.txt");
        std::fs::write(&p, "first\nsecond\nthird").unwrap();
        let r = edit_tool(json!({"path": p.display().to_string(), "edits": [{"oldText": "second\nthird", "newText": "2a\r\n2b\nthird!"}]})).await;
        assert!(!r.is_error);
        assert_eq!(std::fs::read(&p).unwrap(), b"first\n2a\n2b\nthird!");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_mixed_lf_first_line_8544() {
        let dir = tmpdir();
        let p = dir.join("mixed-lf-first.txt");
        std::fs::write(&p, "a\nb\r\nX = 1\r\n").unwrap();
        let r = edit_tool(json!({"path": p.display().to_string(), "edits": [{"oldText": "X = 1", "newText": "X = 2"}]})).await;
        assert!(!r.is_error);
        assert_eq!(std::fs::read(&p).unwrap(), b"a\nb\r\nX = 2\r\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_mixed_crlf_first_line_8544() {
        let dir = tmpdir();
        let p = dir.join("mixed-crlf-first.txt");
        std::fs::write(&p, "a\r\nb\nc").unwrap();
        let r = edit_tool(
            json!({"path": p.display().to_string(), "edits": [{"oldText": "c", "newText": "C"}]}),
        )
        .await;
        assert!(!r.is_error);
        assert_eq!(std::fs::read(&p).unwrap(), b"a\r\nb\nC");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_lone_cr_in_untouched_line_8544() {
        let dir = tmpdir();
        let p = dir.join("lone-cr.txt");
        std::fs::write(&p, "a\rb\nX = 1\n").unwrap();
        let r = edit_tool(json!({"path": p.display().to_string(), "edits": [{"oldText": "X = 1", "newText": "X = 2"}]})).await;
        assert!(!r.is_error);
        assert_eq!(std::fs::read(&p).unwrap(), b"a\rb\nX = 2\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_mixed_endings_multi_edit_inserted_lines_8544() {
        let dir = tmpdir();
        let p = dir.join("mixed-multi.txt");
        std::fs::write(&p, "lf1\nlf2\ncr1\r\ncr2\r\n").unwrap();
        let r = edit_tool(json!({
			"path": p.display().to_string(),
			"edits": [{"oldText": "lf1\n", "newText": "A\nB\n"}, {"oldText": "cr1\n", "newText": "C\nD\n"}]
		})).await;
        assert!(!r.is_error);
        assert_eq!(std::fs::read(&p).unwrap(), b"A\nB\nlf2\nC\r\nD\r\ncr2\r\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_legacy_top_level_old_new_text() {
        // Upstream prepareArguments: top-level oldText/newText fold into edits.
        let dir = tmpdir();
        let p = dir.join("legacy.txt");
        std::fs::write(&p, "before\n").unwrap();
        let path = p.display().to_string();
        let r = edit_tool(json!({"path": path, "oldText": "before", "newText": "after"})).await;
        assert!(!r.is_error);
        assert_eq!(
            text(&r),
            format!("Successfully replaced 1 block(s) in {path}.")
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "after\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_stringified_edits_parsed() {
        let dir = tmpdir();
        let p = dir.join("string-edits.txt");
        std::fs::write(&p, "before\n").unwrap();
        let path = p.display().to_string();
        let r = edit_tool(
            json!({"path": path, "edits": "[{\"oldText\":\"before\",\"newText\":\"after\"}]"}),
        )
        .await;
        assert!(!r.is_error);
        assert_eq!(
            text(&r),
            format!("Successfully replaced 1 block(s) in {path}.")
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "after\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_stringified_edits_invalid_json_is_invalid_input() {
        let dir = tmpdir();
        let p = dir.join("bad-string.txt");
        std::fs::write(&p, "before\n").unwrap();
        let r = edit_tool(json!({"path": p.display().to_string(), "edits": "not json"})).await;
        assert!(r.is_error);
        assert_eq!(
            text(&r),
            "Edit tool input is invalid. edits must contain at least one replacement."
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn edit_missing_path_field_house_error() {
        let r = edit_tool(json!({"edits": [{"oldText": "a", "newText": "b"}]})).await;
        assert!(r.is_error);
        assert_eq!(text(&r), "edit: missing string field `path`");
    }

    // ---- WP-504: bash tool, mirroring the pinned upstream behavior (bash.ts @ 64a15f4) ----

    #[cfg(unix)]
    #[test]
    fn bash_capture_full_log_is_owner_only() {
        // WP-906: the log can hold echoed secrets — 0600 even in the shared
        // temp dir, and the finish() cleanup still removes it.
        use std::os::unix::fs::PermissionsExt;
        let c = BashCapture::new();
        let path = c.path.clone();
        let m = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            m & 0o777,
            0o600,
            "bash full-output log must be 0600, got {:o}",
            m & 0o777
        );
        let (_, truncation) = c.finish();
        assert!(truncation.is_none(), "no data -> no truncation");
        assert!(!path.exists(), "finish must still remove the log");
    }

    // WP-1009 (WP-906 #5): a capture dropped without finish() (cancelled run)
    // must remove its temp log instead of leaking it to the tmp reaper.
    #[test]
    fn bash_capture_drop_without_finish_removes_log() {
        let c = BashCapture::new();
        let path = c.path.clone();
        assert!(path.exists());
        drop(c);
        assert!(!path.exists(), "dropped capture must remove its log");
    }

    /// A finished TRUNCATED capture keeps its log (the result's
    /// `fullOutputPath` points at it); only the drop path leaks today.
    #[test]
    fn bash_capture_finish_truncated_keeps_log_for_full_output() {
        let mut c = BashCapture::new();
        let path = c.path.clone();
        let line = format!("{}\n", "x".repeat(20));
        for _ in 0..(BASH_MAX_LINES + 10) {
            c.feed(line.as_bytes());
        }
        let (_, truncation) = c.finish();
        let t = truncation.expect("> BASH_MAX_LINES must truncate");
        assert_eq!(t.full_output_path, path);
        assert!(path.exists(), "truncated finish keeps the full-output log");
        let _ = std::fs::remove_file(&path);
    }

    /// The `fullOutputPath` details entry (truncated output only).
    fn full_output_path(r: &ExecResult) -> Option<PathBuf> {
        r.details
            .get("fullOutputPath")
            .and_then(Value::as_str)
            .map(PathBuf::from)
    }

    /// VmRSS in kB (Linux only; the memory-bounded check skips elsewhere).
    fn vm_rss_kb() -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            let status = std::fs::read_to_string("/proc/self/status").ok()?;
            status
                .lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    #[tokio::test]
    async fn bash_success_exact_upstream_output() {
        let r = bash_tool(json!({"command": "echo hi"})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "hi\n");
        // WP-802: the upstream structuredContent lives in `details`.
        assert_eq!(r.details["output"], json!("hi\n"));
        assert_eq!(r.details["truncated"], json!(false));
        assert_eq!(r.details["exit_code"], json!(0));
        assert!(r.details["wall_time_seconds"].is_number());
    }

    #[tokio::test]
    async fn bash_no_output_placeholder() {
        let r = bash_tool(json!({"command": "true"})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "(no output)");
        assert_eq!(r.details["output"], json!("(no output)"));
        assert_eq!(r.details["exit_code"], json!(0));
    }

    #[tokio::test]
    async fn bash_stdout_stderr_interleaved_by_arrival() {
        // Sleeps make the arrival order deterministic (each write is consumed before the
        // next one): the contract under test is one merged accumulator in arrival order,
        // without a `[stderr]` block.
        let r = bash_tool(json!({"command": "printf 'a\n'; sleep 0.2; printf 'x\n' >&2; sleep 0.2; printf 'b\n'"})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "a\nx\nb\n");
        assert_eq!(r.details["exit_code"], json!(0));
    }

    #[tokio::test]
    async fn bash_nonzero_exit_with_stderr_golden() {
        let r = bash_tool(json!({"command": "echo out; echo err >&2; exit 3"})).await;
        assert!(r.is_error);
        assert_eq!(text(&r), "out\nerr\n\n\nCommand exited with code 3");
        assert_eq!(r.details["exit_code"], json!(3));
        assert_eq!(
            r.details["output"],
            json!("out\nerr\n\n\nCommand exited with code 3")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_signal_killed_exit_137_golden() {
        let r = bash_tool(json!({"command": "kill -9 $$"})).await;
        assert!(r.is_error);
        // Upstream resolves a signal death to 128 + the signal number.
        assert_eq!(text(&r), "(no output)\n\nCommand exited with code 137");
    }

    #[tokio::test]
    async fn bash_timeout_kills_sleep_fast() {
        let started = std::time::Instant::now();
        let r = bash_tool(json!({"command": "sleep 5", "timeout": 1})).await;
        let elapsed = started.elapsed();
        assert!(r.is_error);
        assert_eq!(text(&r), "Command timed out after 1 seconds");
        assert!(
            elapsed >= std::time::Duration::from_secs(1),
            "killed before the deadline: {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "timeout kill not fast: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn bash_timeout_reports_output_so_far() {
        let r = bash_tool(json!({"command": "echo started; sleep 30", "timeout": 1})).await;
        assert!(r.is_error);
        assert_eq!(text(&r), "started\n\n\nCommand timed out after 1 seconds");
    }

    #[tokio::test]
    async fn bash_timeout_invalid_values_upstream_error() {
        for timeout in [json!(0), json!(-5), json!("5")] {
            let r = bash_tool(json!({"command": "echo x", "timeout": timeout})).await;
            assert!(r.is_error, "timeout {timeout}");
            assert_eq!(
                text(&r),
                "Invalid timeout: must be a finite number of seconds",
                "timeout {timeout}"
            );
        }
    }

    #[tokio::test]
    async fn bash_timeout_invalid_max_upstream_error() {
        let r = bash_tool(json!({"command": "echo x", "timeout": 2147484})).await;
        assert!(r.is_error);
        assert_eq!(text(&r), "Invalid timeout: maximum is 2147483.647 seconds");
    }

    /// E5S17 (bug round 4): the watchdog's kill helper — kills a live child
    /// by PID (spawned helper process, no libc dependency; the watchdog in
    /// `run_shell` calls it at the deadline). The Windows variant (`taskkill
    /// /F /T`) is judged by the e2e on Windows CI; this pins the Unix
    /// mechanism + the reap (no zombie).
    #[cfg(unix)]
    #[test]
    fn watchdog_kill_kills_a_live_pid() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        watchdog_kill(pid);
        let status = child.wait().unwrap();
        assert!(!status.success(), "the child must be killed: {status}");
    }

    #[tokio::test]
    async fn bash_truncation_10mb_lines_golden() {
        let rss_before = vm_rss_kb();
        let r = bash_tool(json!({"command": "yes x | head -n 5242880"})).await;
        let rss_after = vm_rss_kb();
        assert!(!r.is_error);
        // 5242880 "x" lines = exactly 10MB: the tail keeps the last 2000 lines.
        let body: String = (0..2000).map(|_| "x").collect::<Vec<_>>().join("\n");
        let full = full_output_path(&r).expect("fullOutputPath when truncated");
        let expected = format!(
            "{body}\n\n[Showing lines 5240881-5242880 of 5242880. Full output: {}]",
            full.display()
        );
        assert_eq!(text(&r), expected);
        let t = &r.details["truncation"];
        assert_eq!(t["content"], json!(body));
        assert_eq!(t["truncated"], json!(true));
        assert_eq!(t["truncatedBy"], json!("lines"));
        assert_eq!(t["totalLines"], json!(5242880));
        assert_eq!(t["totalBytes"], json!(10485760));
        assert_eq!(t["outputLines"], json!(2000));
        assert_eq!(t["outputBytes"], json!(3999));
        assert_eq!(t["lastLinePartial"], json!(false));
        assert_eq!(t["firstLineExceedsLimit"], json!(false));
        assert_eq!(t["maxLines"], json!(2000));
        assert_eq!(t["maxBytes"], json!(51200));
        assert_eq!(r.details["fullOutputPath"], json!(full.to_string_lossy()));
        // The complete output went to the temp file, not into the result.
        let file_name = full.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            file_name.starts_with("pi-bash-") && file_name.ends_with(".log"),
            "{file_name}"
        );
        assert_eq!(std::fs::metadata(&full).unwrap().len(), 10485760);
        std::fs::remove_file(&full).unwrap();
        // Memory bounded: the capture holds a rolling tail, not the 10MB.
        if let (Some(before), Some(after)) = (rss_before, rss_after) {
            assert!(
                after.saturating_sub(before) < 15_000,
                "RSS grew {before} -> {after} kB; the bash capture must stay bounded"
            );
        }
    }

    #[tokio::test]
    async fn bash_truncation_10mb_single_line_golden() {
        let r = bash_tool(json!({"command": "yes x | head -c 20971520 | tr -d '\n'"})).await;
        assert!(!r.is_error);
        // One 10MB line: the tail keeps its last 50KB (partial first line).
        let body = "x".repeat(51200);
        let full = full_output_path(&r).expect("fullOutputPath when truncated");
        let expected = format!(
            "{body}\n\n[Showing last 50.0KB of line 1 (line is 10.0MB). Full output: {}]",
            full.display()
        );
        assert_eq!(text(&r), expected);
        let t = &r.details["truncation"];
        assert_eq!(t["content"], json!(body));
        assert_eq!(t["truncatedBy"], json!("bytes"));
        assert_eq!(t["totalLines"], json!(1));
        assert_eq!(t["totalBytes"], json!(10485760));
        assert_eq!(t["outputLines"], json!(1));
        assert_eq!(t["outputBytes"], json!(51200));
        assert_eq!(t["lastLinePartial"], json!(true));
        assert_eq!(std::fs::metadata(&full).unwrap().len(), 10485760);
        std::fs::remove_file(&full).unwrap();
    }

    #[tokio::test]
    async fn bash_truncation_bytes_limit_clause_golden() {
        let r = bash_tool(
            json!({"command": "yes aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa | head -n 3000"}),
        )
        .await;
        assert!(!r.is_error);
        // 3000 lines of 40 'a' (123000 bytes): the byte cap breaks the tail first.
        let body: String = (0..1248)
            .map(|_| "a".repeat(40))
            .collect::<Vec<_>>()
            .join("\n");
        let full = full_output_path(&r).expect("fullOutputPath when truncated");
        let expected = format!(
            "{body}\n\n[Showing lines 1753-3000 of 3000 (50.0KB limit). Full output: {}]",
            full.display()
        );
        assert_eq!(text(&r), expected);
        let t = &r.details["truncation"];
        assert_eq!(t["truncatedBy"], json!("bytes"));
        assert_eq!(t["totalLines"], json!(3000));
        assert_eq!(t["totalBytes"], json!(123000));
        assert_eq!(t["outputLines"], json!(1248));
        assert_eq!(t["outputBytes"], json!(51167));
        std::fs::remove_file(&full).unwrap();
    }

    #[tokio::test]
    async fn bash_schema_upstream_description_and_timeout_param() {
        let bash = schemas().into_iter().find(|s| s["name"] == "bash").unwrap();
        assert_eq!(
			bash["description"],
			"Execute a bash command in the current working directory. Returns stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds."
		);
        assert_eq!(
            bash["parameters"]["properties"]["command"]["description"],
            "Shell command to execute"
        );
        assert_eq!(
            bash["parameters"]["properties"]["timeout"]["type"],
            "number"
        );
        assert_eq!(
            bash["parameters"]["properties"]["timeout"]["description"],
            "Timeout in seconds (optional, no default timeout)"
        );
        assert_eq!(bash["parameters"]["required"], json!(["command"]));
    }

    #[tokio::test]
    async fn bash_missing_command_preserved_v0_error() {
        // PRESERVE: the field-validation message predates WP-504 and must not change.
        let r = bash_tool(json!({})).await;
        assert!(r.is_error);
        assert_eq!(text(&r), "bash: missing string field `command`");
    }

    #[tokio::test]
    async fn preserve_tool_registration_and_write_dispatch() {
        // PRESERVE: WP-503 adds edit to schemas()/is_builtin()/execute(); the existing
        // entries and the write dispatch (pinned by WP-502) must be unchanged. E5S4
        // appends the four remaining upstream built-ins (order: v0 set first).
        let names: Vec<String> = schemas()
            .into_iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "bash",
                "read",
                "write",
                "edit",
                "grep",
                "find",
                "ls",
                "powershell"
            ]
        );
        assert!(
            is_builtin("bash")
                && is_builtin("read")
                && is_builtin("write")
                && is_builtin("edit")
                && is_builtin("grep")
                && is_builtin("find")
                && is_builtin("ls")
                && is_builtin("powershell")
        );
        assert!(!is_builtin("nope"));
        let dir = tmpdir();
        let p = dir.join("preserve.txt");
        let r = write_tool(json!({"path": p.display().to_string(), "content": "hi"})).await;
        assert!(!r.is_error);
        assert_eq!(text(&r), format!("Successfully wrote to {}", p.display()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // WP-506: the built-in schemas must equal the upstream-generated schemas
    // (golden files from the pinned upstream, tests/fixtures/tool-schemas/).
    #[test]
    fn builtin_schemas_match_upstream_goldens() {
        for name in [
            "bash",
            "read",
            "write",
            "edit",
            "grep",
            "find",
            "ls",
            "powershell",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("tests/fixtures/tool-schemas/{name}.json"));
            let golden: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let actual = schemas()
                .into_iter()
                .find(|s| s["name"] == name)
                .unwrap_or_else(|| panic!("built-in {name} missing from schemas()"));
            assert_eq!(
                actual, golden,
                "built-in {name} schema diverges from upstream"
            );
        }
    }

    // WP-506: upstream registry precedence — extension tools shadow built-ins by
    // name (shadowed entry keeps its position), new extension tools append.
    #[test]
    fn merge_with_extensions_shadowing() {
        let ext = vec![
            json!({"name":"read","description":"shadow","parameters":{"type":"object","properties":{},"required":[]}}),
            json!({"name":"custom","description":"extra","parameters":{"type":"object","properties":{},"required":[]}}),
        ];
        let merged = merge_with_extensions(schemas(), ext);
        let names: Vec<&str> = merged.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(
            names,
            vec![
                "bash",
                "read",
                "write",
                "edit",
                "grep",
                "find",
                "ls",
                "powershell",
                "custom",
            ],
            "shadowed read keeps its position, custom appends"
        );
        assert_eq!(
            merged[1]["description"], "shadow",
            "extension tool shadows the built-in read"
        );
        // Unchanged built-ins stay intact.
        let plain = merge_with_extensions(schemas(), vec![]);
        assert_eq!(plain, schemas());
    }

    // --- E5S4: the four new built-ins (fixture tests, upstream behavior). ---

    #[tokio::test]
    async fn grep_matches_relative_paths_and_context() {
        let dir = tmpdir();
        std::fs::write(
            dir.join("a.txt"),
            "line one\nNEEDLE alpha\nline three\nline four\nNEEDLE beta\n",
        )
        .unwrap();
        std::fs::write(dir.join("b.txt"), "no match here\nNEEDLE gamma\n").unwrap();
        let r = execute(
            "grep",
            &json!({"pattern": "NEEDLE", "path": dir.to_string_lossy(), "context": 1}),
        )
        .await;
        assert!(!r.is_error, "{}", text(&r));
        let t = text(&r);
        // Upstream order: the context before a match precedes it (both files).
        let expected = format!(
            "a.txt-1- line one\na.txt:2: NEEDLE alpha\na.txt-3- line three\na.txt-4- line four\na.txt:5: NEEDLE beta\nb.txt-1- no match here\nb.txt:2: NEEDLE gamma"
        );
        assert_eq!(t, expected, "{t}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn grep_limit_notice_and_details() {
        let dir = tmpdir();
        std::fs::write(dir.join("a.txt"), "NEEDLE 1\nNEEDLE 2\nNEEDLE 3\n").unwrap();
        let r = execute(
            "grep",
            &json!({"pattern": "NEEDLE", "path": dir.to_string_lossy(), "limit": 2}),
        )
        .await;
        assert!(!r.is_error, "{}", text(&r));
        let t = text(&r);
        assert!(
            t.starts_with("a.txt:1: NEEDLE 1\na.txt:2: NEEDLE 2\n\n["),
            "two matches then the notice\n{t}"
        );
        assert!(
            t.contains("[2 matches limit reached. Use limit=4 for more, or refine pattern]"),
            "{t}"
        );
        assert_eq!(r.details["matchLimitReached"], json!(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn grep_literal_and_ignore_case_and_file_path() {
        let dir = tmpdir();
        std::fs::write(dir.join("a.txt"), "a.b\naxb\nab\n").unwrap();
        // Regex default: the dot is any char — lines 1 and 2 (line 3 is too short).
        let r = execute(
            "grep",
            &json!({"pattern": "a.b", "path": dir.to_string_lossy()}),
        )
        .await;
        assert_eq!(text(&r), "a.txt:1: a.b\na.txt:2: axb", "{}", text(&r));
        // Literal: the dot is exact — only line 1.
        let r = execute(
            "grep",
            &json!({"pattern": "a.b", "path": dir.to_string_lossy(), "literal": true}),
        )
        .await;
        assert_eq!(text(&r), "a.txt:1: a.b", "{}", text(&r));
        // ignoreCase: an uppercase pattern matches the lowercase lines.
        let r = execute(
            "grep",
            &json!({"pattern": "A.B", "path": dir.to_string_lossy(), "ignoreCase": true}),
        )
        .await;
        assert_eq!(text(&r), "a.txt:1: a.b\na.txt:2: axb", "{}", text(&r));
        // Single-file search: the basename in the output.
        let r = execute(
            "grep",
            &json!({"pattern": "ab", "path": dir.join("a.txt").to_string_lossy(), "literal": true}),
        )
        .await;
        assert_eq!(text(&r), "a.txt:3: ab", "{}", text(&r));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn grep_no_matches_and_path_not_found() {
        let dir = tmpdir();
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        let r = execute(
            "grep",
            &json!({"pattern": "NOPE", "path": dir.to_string_lossy()}),
        )
        .await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "No matches found");
        let r = execute(
            "grep",
            &json!({"pattern": "x", "path": dir.join("missing").to_string_lossy()}),
        )
        .await;
        assert!(r.is_error);
        assert!(text(&r).starts_with("Path not found:"), "{}", text(&r));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    #[cfg(not(windows))]
    async fn find_basename_pattern_any_depth_and_path_pattern_anchored() {
        let dir = tmpdir();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("x.txt"), "x").unwrap();
        std::fs::write(dir.join("sub").join("y.txt"), "y").unwrap();
        std::fs::write(dir.join("sub").join("z.md"), "z").unwrap();
        std::fs::write(dir.join("top.md"), "t").unwrap();
        // "*.txt" (no "/") matches file names at any depth.
        let r = execute(
            "find",
            &json!({"pattern": "*.txt", "path": dir.to_string_lossy()}),
        )
        .await;
        assert!(!r.is_error, "{}", text(&r));
        let t = text(&r);
        let mut out: Vec<&str> = t.lines().collect();
        out.sort();
        assert_eq!(out, vec!["sub/y.txt", "x.txt"], "{t}");
        // "sub/*.txt" (a path pattern) is anchored at the search root.
        let r = execute(
            "find",
            &json!({"pattern": "sub/*.txt", "path": dir.to_string_lossy()}),
        )
        .await;
        assert_eq!(text(&r), "sub/y.txt", "{}", text(&r));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    #[cfg(not(windows))]
    async fn find_limit_no_matches_and_path_not_found() {
        let dir = tmpdir();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        std::fs::write(dir.join("c.txt"), "c").unwrap();
        let r = execute(
            "find",
            &json!({"pattern": "*.txt", "path": dir.to_string_lossy(), "limit": 2}),
        )
        .await;
        assert!(!r.is_error, "{}", text(&r));
        let t = text(&r);
        let out: Vec<&str> = t.lines().take_while(|l| !l.is_empty()).collect();
        assert_eq!(out.len(), 2, "{t}");
        assert!(
            t.contains("[2 results limit reached. Use limit=4 for more, or refine pattern]"),
            "{t}"
        );
        assert_eq!(r.details["resultLimitReached"], json!(2));
        let r = execute(
            "find",
            &json!({"pattern": "*.nope", "path": dir.to_string_lossy()}),
        )
        .await;
        assert!(!r.is_error);
        assert_eq!(text(&r), "No files found matching pattern");
        let r = execute(
            "find",
            &json!({"pattern": "*.txt", "path": dir.join("missing").to_string_lossy()}),
        )
        .await;
        assert!(r.is_error);
        assert!(text(&r).starts_with("Path not found:"), "{}", text(&r));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn ls_sorted_dotfiles_dir_suffix_and_limits() {
        let dir = tmpdir();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join(".hidden"), "h").unwrap();
        std::fs::write(dir.join("10.txt"), "10").unwrap();
        std::fs::write(dir.join("2.txt"), "2").unwrap();
        std::fs::write(dir.join("a.md"), "a").unwrap();
        std::fs::write(dir.join("B.txt"), "B").unwrap();
        std::fs::write(dir.join("sub").join("in.txt"), "in").unwrap();
        let r = execute("ls", &json!({"path": dir.to_string_lossy()})).await;
        assert!(!r.is_error, "{}", text(&r));
        // Case-insensitive alphabetical: .hidden < 10.txt < 2.txt < a.md < B.txt < sub/.
        assert_eq!(
            text(&r),
            ".hidden\n10.txt\n2.txt\na.md\nB.txt\nsub/",
            "{}",
            text(&r)
        );
        // The entry limit + notice.
        let r = execute("ls", &json!({"path": dir.to_string_lossy(), "limit": 2})).await;
        let t = text(&r);
        let out: Vec<&str> = t.lines().take_while(|l| !l.is_empty()).collect();
        assert_eq!(out.len(), 2, "{t}");
        assert!(
            t.contains("[2 entries limit reached. Use limit=4 for more]"),
            "{t}"
        );
        assert_eq!(r.details["entryLimitReached"], json!(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn ls_empty_and_not_a_directory() {
        let dir = tmpdir();
        let r = execute("ls", &json!({"path": dir.to_string_lossy()})).await;
        assert_eq!(text(&r), "(empty directory)");
        let f = dir.join("f.txt");
        std::fs::write(&f, "x").unwrap();
        let r = execute("ls", &json!({"path": f.to_string_lossy()})).await;
        assert!(r.is_error);
        assert!(text(&r).starts_with("Not a directory:"), "{}", text(&r));
        let r = execute(
            "ls",
            &json!({"path": dir.join("missing").to_string_lossy()}),
        )
        .await;
        assert!(r.is_error);
        assert!(text(&r).starts_with("Path not found:"), "{}", text(&r));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn find_windows_basic() {
        // fd on Windows normalizes path casing (the runner's short temp name
        // vs the resolved one), so the strict relative-path assertions are
        // unix-only — here: the files are found, the others are not.
        let dir = tmpdir();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("x.txt"), "x").unwrap();
        std::fs::write(dir.join("sub").join("y.txt"), "y").unwrap();
        std::fs::write(dir.join("top.md"), "t").unwrap();
        let r = execute(
            "find",
            &json!({"pattern": "*.txt", "path": dir.to_string_lossy()}),
        )
        .await;
        assert!(!r.is_error, "{}", text(&r));
        let t = text(&r);
        assert!(t.contains("x.txt"), "{t}");
        assert!(t.contains("y.txt"), "{t}");
        assert!(!t.contains("top.md"), "{t}");
        let r = execute(
            "find",
            &json!({"pattern": "*.nope", "path": dir.to_string_lossy()}),
        )
        .await;
        assert_eq!(text(&r), "No files found matching pattern");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn powershell_requires_windows() {
        let r = execute("powershell", &json!({"command": "Write-Output hi"})).await;
        #[cfg(not(windows))]
        {
            assert!(r.is_error);
            assert_eq!(
                text(&r),
                "The powershell tool is only available on Windows."
            );
        }
        #[cfg(windows)]
        {
            assert!(!r.is_error, "{}", text(&r));
            assert!(text(&r).contains("hi"), "{}", text(&r));
            assert_eq!(r.details["exit_code"], json!(0));
        }
    }

    // --- E5S4 part 2: selection semantics (upstream settings-manager /
    // sdk.ts / cli args, pinned). ---

    #[test]
    fn tool_list_error_rules() {
        let s = |e: &[&str]| e.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(tool_list_error(&s(&[])), None);
        assert_eq!(tool_list_error(&s(&["read", "bash"])), None);
        assert_eq!(tool_list_error(&s(&["+grep", "-bash"])), None);
        assert_eq!(
            tool_list_error(&s(&["read", "+grep"])).as_deref(),
            Some("tool names cannot be mixed with +name or -name entries")
        );
        assert!(tool_list_error(&s(&["+read*"])).unwrap().contains("+read*"));
    }

    #[test]
    fn apply_tool_modifiers_in_order() {
        let d = || {
            default_tool_names()
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        // Upstream example: defaults minus bash plus grep.
        assert_eq!(
            apply_tool_modifiers(&d(), &["-bash".into(), "+grep".into()]),
            vec!["read", "write", "edit", "grep"]
        );
        // Order matters: remove after the add removes the added tool.
        assert_eq!(
            apply_tool_modifiers(&d(), &["+grep".into(), "-grep".into()]),
            vec!["bash", "read", "write", "edit"]
        );
        // A duplicate add is a no-op.
        assert_eq!(
            apply_tool_modifiers(&d(), &["+read".into()]),
            vec!["bash", "read", "write", "edit"]
        );
    }

    #[test]
    fn resolve_default_tools_semantics() {
        let d = || {
            default_tool_names()
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        // Plain names replace the inherited selection.
        assert_eq!(
            resolve_default_tools(&["read".into(), "bash".into()]),
            vec!["read", "bash"]
        );
        // All-modifier entries modify the default.
        assert_eq!(
            resolve_default_tools(&["+grep".into()]),
            vec!["bash", "read", "write", "edit", "grep"]
        );
        // An empty list = no built-ins by default (upstream).
        assert_eq!(resolve_default_tools(&[]), Vec::<String>::new());
        // Plain names take the base; the modifiers still apply to it.
        assert_eq!(
            resolve_default_tools(&["read".into(), "+bash".into()]),
            vec!["read", "bash"]
        );
        assert_eq!(d().len(), 4, "the default is the upstream four");
    }

    #[test]
    fn tool_name_matching_exact_and_globs() {
        let e = vec![
            "read".to_string(),
            "mcp__weather__get*".to_string(),
            "find".to_string(),
        ];
        assert!(tool_name_matches(&e, "read"));
        assert!(tool_name_matches(&e, "mcp__weather__get_forecast"));
        assert!(!tool_name_matches(&e, "mcp__other__get"));
        assert!(tool_name_matches(&e, "find"));
        assert!(!tool_name_matches(&e, "bash"));
        // `*` matches any characters (including empty); the rest literal.
        assert!(tool_name_matches(&["*".into()], "mcp__x__y"));
        assert!(tool_name_matches(&["mcp*".into()], "mcp__x__y"));
        assert!(!tool_name_matches(&["mcp*".into()], "x"));
    }

    #[test]
    fn selection_defaults_to_the_upstream_four() {
        let sel = compute_tool_selection(None, None, None, false, false);
        assert_eq!(sel.builtins, vec!["bash", "read", "write", "edit"]);
        assert_eq!(sel.mcp_allowed, None);
        assert_eq!(sel.ext_allowed, None);
        assert_eq!(sel.exclude, None);
    }

    #[test]
    fn selection_setting_replacement_and_modifiers() {
        // Replacement (plain names).
        let sel = compute_tool_selection(Some(vec!["read".into()]), None, None, false, false);
        assert_eq!(sel.builtins, vec!["read"]);
        // Modifiers on the default.
        let sel = compute_tool_selection(Some(vec!["+grep".into()]), None, None, false, false);
        assert_eq!(sel.builtins, vec!["bash", "read", "write", "edit", "grep"]);
        // Empty setting = no built-ins by default.
        let sel = compute_tool_selection(Some(vec![]), None, None, false, false);
        assert_eq!(sel.builtins, Vec::<String>::new());
    }

    #[test]
    fn selection_cli_tools_modifier_and_plain() {
        // Modifiers: applied to the default (or the setting), no allowlist
        // for MCP/extension.
        let sel = compute_tool_selection(None, Some(vec!["+grep".into()]), None, false, false);
        assert_eq!(sel.builtins, vec!["bash", "read", "write", "edit", "grep"]);
        assert_eq!(sel.mcp_allowed, None);
        assert_eq!(sel.ext_allowed, None);
        // Modifiers under the setting.
        let sel = compute_tool_selection(
            Some(vec!["read".into(), "bash".into()]),
            Some(vec!["+grep".into()]),
            None,
            false,
            false,
        );
        assert_eq!(sel.builtins, vec!["read", "bash", "grep"]);
        // A plain allowlist replaces built-ins and filters extension tools;
        // MCP is kept unless an entry starts with `mcp__`.
        let sel = compute_tool_selection(
            None,
            Some(vec!["read".into(), "bash".into()]),
            None,
            false,
            false,
        );
        assert_eq!(sel.builtins, vec!["read", "bash"]);
        assert_eq!(sel.mcp_allowed, None);
        assert_eq!(sel.ext_allowed, Some(vec!["read".into(), "bash".into()]));
        // An `mcp__` entry turns MCP into a filtered set.
        let sel = compute_tool_selection(
            None,
            Some(vec!["read".into(), "mcp__weather__*".into()]),
            None,
            false,
            false,
        );
        assert_eq!(sel.mcp_allowed, Some(vec!["mcp__weather__*".into()]));
    }

    #[test]
    fn selection_no_tools_disables_all() {
        // --no-tools: no built-ins, no MCP, no extension tools.
        let sel = compute_tool_selection(None, None, None, true, false);
        assert_eq!(sel.builtins, Vec::<String>::new());
        assert_eq!(sel.mcp_allowed, Some(Vec::<String>::new()));
        assert_eq!(sel.ext_allowed, Some(Vec::<String>::new()));
        // --no-builtin-tools: only the built-ins are disabled.
        let sel = compute_tool_selection(None, None, None, false, true);
        assert_eq!(sel.builtins, Vec::<String>::new());
        assert_eq!(sel.mcp_allowed, None);
        assert_eq!(sel.ext_allowed, None);
    }

    #[test]
    fn selection_exclude_tools_removes_everywhere() {
        let sel = compute_tool_selection(
            None,
            None,
            Some(vec!["write".into(), "bash".into()]),
            false,
            false,
        );
        // Excluded built-ins drop out of the active set.
        assert_eq!(sel.builtins, vec!["read", "edit"]);
        assert!(sel.excluded("write"));
        assert!(sel.excluded("bash"));
        assert!(!sel.excluded("read"));
        // Excludes apply to MCP + extension names too (patterns work).
        let sel = compute_tool_selection(None, None, Some(vec!["mcp__*".into()]), false, false);
        assert!(sel.excluded("mcp__anything__x"));
    }

    #[test]
    fn selection_modifier_with_no_tools_is_the_allowlist() {
        // Modifiers + --no-tools: the selection becomes the allowlist.
        let sel = compute_tool_selection(None, Some(vec!["+grep".into()]), None, true, false);
        assert_eq!(sel.builtins, vec!["grep"]);
        assert_eq!(sel.ext_allowed, Some(vec!["grep".into()]));
        assert_eq!(sel.mcp_allowed, Some(Vec::<String>::new()));
    }
}
