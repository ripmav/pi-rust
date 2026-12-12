//! Session files in the UPSTREAM JSONL v3 format (WP-304): the same schema
//! pi's `SessionManager` writes, so `pi-rust` sessions open in pi and vice
//! versa.
//!
//! File layout: line 1 = header `{type:"session", version:3, id, timestamp,
//! cwd, parentSession?}`; then entries, each `{type, id, parentId,
//! timestamp}` with a per-type payload:
//! - `message` {message: AgentMessage}
//! - `session_info` {name?}
//! - `custom` {customType, data?} (extension `appendEntry`)
//! - `thinking_level_change` {thinkingLevel}
//! - `model_change` {provider, modelId}
//!
//! Entries form a tree via `id`/`parentId`; the current conversation is the
//! path root → leaf. v0 writes linear chains; `load` follows the leaf chain
//! (branching is handled structurally, forking a branch is T5/WP-305).
//!
//! Timestamps are ISO-8601 strings (upstream `new Date().toISOString()`).
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// E5S12 (`--no-session`): the sentinel path of an in-memory session —
/// no file backs it. The session-swap paths must never derive a new
/// file's dir from it: `Path::new(":memory:").parent()` is `""` (the
/// process CWD), which would write `<ts>_<uuid>.jsonl` into the user's
/// current directory. `Session::is_in_memory` checks it.
pub const MEMORY_SENTINEL: &str = ":memory:";

pub struct Session {
    /// WP-609: identity fields are lock-protected — the TUI's runtime
    /// resume (`resume_from`) swaps them in place.
    pub path: Mutex<PathBuf>,
    pub id: Mutex<String>,
    pub cwd: Mutex<String>,
    pub parent_session: Mutex<Option<String>>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Session({})", self.path.lock().unwrap().display())
    }
}

struct Inner {
    name: Option<String>,
    entries: Vec<Value>,
    messages: Vec<Value>, // AgentMessage transcript (root→leaf order)
    leaf_id: Option<String>,
    /// `None` for the in-memory session (`--no-session`, upstream
    /// `SessionManager.inMemory`): entries live only in `entries`/`messages`.
    file: Option<File>,
}

impl Inner {
    fn write_line(file: &mut File, v: &Value) {
        let _ = writeln!(file, "{}", v);
        let _ = file.flush();
    }

    fn push(&mut self, entry: Value) {
        self.entries.push(entry.clone());
        self.leaf_id = entry.get("id").and_then(Value::as_str).map(str::to_string);
        if let Some(f) = self.file.as_mut() {
            Self::write_line(f, &entry);
        }
    }

    /// Appends an AgentMessage as a `message` entry (or `custom_message`
    /// for non-AgentMessage roles). Returns the entry id.
    fn append_message(&mut self, msg: &Value) -> String {
        let id = new_entry_id();
        let ts = now_iso();
        let role = msg.get("role").and_then(Value::as_str);
        let e = match role {
            Some("user" | "assistant" | "toolResult") => {
                json!({"type":"message","id":id,"parentId":self.leaf_id,"timestamp":ts,"message":msg})
            }
            _ => json!({"type":"custom_message","id":id,"parentId":self.leaf_id,"timestamp":ts,
                "customType":"pi-rust","role":role.unwrap_or("unknown"),"message":msg}),
        };
        if e["type"] == "message" {
            self.messages.push(msg.clone());
        }
        self.push(e);
        id
    }

    /// Persists a sidecar `session_append_entry` payload (`{type:"custom",
    /// customType, data}`) as a `custom` entry.
    fn append_entry(&mut self, entry: Value) {
        let custom_type = entry.get("customType").cloned().unwrap_or(json!("pi-rust"));
        let data = entry.get("data").cloned().unwrap_or(Value::Null);
        self.push(
            json!({"type":"custom","id":new_entry_id(),"parentId":self.leaf_id,
            "timestamp":now_iso(),"customType":custom_type,"data":data}),
        );
    }

    /// WP-1216: the upstream `custom_message` entry (extension custom
    /// message) — entry-level `customType`/`content`/`display`
    /// (the `CustomMessageEntry` shape), joined into the in-memory
    /// transcript as a `role: "custom"` message (it flows into
    /// `build_conversation` + `convert_to_llm` and the `agent_end`
    /// `messages`).
    fn append_custom_message(
        &mut self,
        custom_type: &str,
        content: Vec<Value>,
        display: bool,
    ) -> String {
        let id = new_entry_id();
        let ts = now_iso();
        let msg = json!({"role":"custom","customType":custom_type,"content":content,
            "display":display,"timestamp":ts});
        self.push(
            json!({"type":"custom_message","id":id,"parentId":self.leaf_id,
            "timestamp":ts,"customType":custom_type,"content":content,"display":display}),
        );
        self.messages.push(msg);
        id
    }

    fn set_name(&mut self, name: Option<String>) {
        // Upstream appendSessionInfo sanitization: newline runs collapse
        // to a single space, then trim (an empty result clears the title —
        // upstream getSessionName treats `""` as unset). The entry always
        // carries the sanitized string ("" when clearing), matching the
        // upstream file shape.
        let sanitized = name
            .map(|n| {
                let mut out = String::new();
                let mut pending = false;
                for c in n.chars() {
                    if c == '\r' || c == '\n' {
                        pending = true;
                    } else {
                        if pending {
                            out.push(' ');
                        }
                        out.push(c);
                        pending = false;
                    }
                }
                out.trim().to_string()
            })
            .filter(|n| !n.is_empty());
        if sanitized.as_deref() == self.name.as_deref() {
            return;
        }
        self.name = sanitized;
        self.push(
            json!({"type":"session_info","id":new_entry_id(),"parentId":self.leaf_id,
            "timestamp":now_iso(),"name":self.name.clone().unwrap_or_default()}),
        );
    }

    fn set_thinking_level(&mut self, level: &str) {
        self.push(
            json!({"type":"thinking_level_change","id":new_entry_id(),"parentId":self.leaf_id,
            "timestamp":now_iso(),"thinkingLevel":level}),
        );
    }

    fn set_model(&mut self, provider: &str, model: &str) {
        self.push(
            json!({"type":"model_change","id":new_entry_id(),"parentId":self.leaf_id,
            "timestamp":now_iso(),"provider":provider,"modelId":model}),
        );
    }

    fn set_usage(&mut self, usage: &crate::model::Usage, cost_usd: f64) {
        self.push(
            json!({"type":"usage","id":new_entry_id(),"parentId":self.leaf_id,
            "timestamp":now_iso(),
            "usage":{"input":usage.input,"output":usage.output,
                     "cacheRead":usage.cache_read,"cacheWrite":usage.cache_write},
            "costUsd":cost_usd}),
        );
    }

    /// WP-704: append a compaction entry (upstream CompactionEntry shape)
    /// and re-project the transcript (upstream: the session is reloaded after
    /// compaction). `fromHook` is written only for extension-supplied
    /// summaries; `usage`/`systemMessage` are included when available.
    #[allow(clippy::too_many_arguments)]
    fn append_compaction(
        &mut self,
        reason: &str,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: u64,
        usage: Option<&crate::model::Usage>,
        from_hook: bool,
        system_message: Option<&Value>,
    ) -> String {
        let id = new_entry_id();
        let mut e = json!({"type":"compaction","id":id,"parentId":self.leaf_id,"timestamp":now_iso(),
            "summary":summary,"firstKeptEntryId":first_kept_entry_id,"tokensBefore":tokens_before,
            "reason":reason});
        if let Some(u) = usage {
            e["usage"] = json!({"input":u.input,"output":u.output,"cacheRead":u.cache_read,"cacheWrite":u.cache_write});
        }
        if from_hook {
            e["fromHook"] = json!(true);
        }
        if let Some(s) = system_message {
            e["systemMessage"] = s.clone();
        }
        self.push(e);
        self.messages = project_messages(&self.entries);
        id
    }
}

fn new_entry_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// ISO-8601 UTC with millisecond precision (upstream `toISOString()` shape).
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// WP-802: epoch-milliseconds timestamp (the upstream wire form).
pub fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// ISO-8601 UTC from unix seconds (list-sessions `updated`).
pub fn iso_from_secs(secs: u64) -> String {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// Millisecond epoch (bridge event timestamps; the session FILE uses ISO).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Upstream `getDefaultSessionDirPath` encoding: `--<cwd>` with the leading
/// `/` (or `\`) removed and every `/ \ :` replaced by `-`, wrapped in `--`.
pub fn encode_cwd(cwd: &str) -> String {
    let stripped = cwd.trim_start_matches(['/', '\\']);
    let safe: String = stripped
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            c => c,
        })
        .collect();
    format!("--{safe}--")
}

// ============================================================================
// WP-704: context compaction — port of upstream core/compaction (pin 64a15f4):
// threshold, token estimate, cut point, summarization prompts/serialization,
// and the compaction-aware transcript projection (buildContextEntries).
// ============================================================================

/// Upstream DEFAULT_COMPACTION_SETTINGS (compaction.ts).
pub const DEFAULT_RESERVE_TOKENS: u64 = 16384;
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20000;

const ESTIMATED_IMAGE_CHARS: u64 = 4800;
const TOOL_RESULT_MAX_CHARS: usize = 2000;

/// Verbatim port of upstream core/compaction/utils.ts:162 (pin 64a15f4).
pub const SUMMARIZATION_SYSTEM_PROMPT: &str = r##"You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.

Do NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary."##;

/// Verbatim port of upstream core/compaction/compaction.ts:507 (pin 64a15f4).
pub const SUMMARIZATION_PROMPT: &str = r##"The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages."##;

/// Verbatim port of upstream core/compaction/compaction.ts:577 (pin 64a15f4).
pub const UPDATE_SUMMARIZATION_PROMPT: &str = r##"The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use this EXACT format:

## Goal
[Preserve existing goals, add new ones if the task expanded]

## Constraints & Preferences
- [Preserve existing, add new ones discovered]

## Progress
### Done
- [x] [Include previously done items AND newly completed items]

### In Progress
- [ ] [Current work - update based on progress]

### Blocked
- [Current blockers - remove if resolved]

## Key Decisions
- **[Decision]**: [Brief rationale] (preserve all previous, add new)

## Next Steps
1. [Update based on current state]

## Critical Context
- [Preserve important context, add new if needed]

Keep each section concise. Preserve exact file paths, function names, and error messages."##;

/// Upstream estimateTextAndImageContentChars: string or text blocks count
/// their chars; an image block counts as ESTIMATED_IMAGE_CHARS.
fn content_chars(content: &Value) -> u64 {
    match content {
        Value::String(s) => s.chars().count() as u64,
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match b.get("type").and_then(Value::as_str) {
                Some("text") => b
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|t| t.chars().count() as u64)
                    .unwrap_or(0),
                Some("image") => ESTIMATED_IMAGE_CHARS,
                _ => 0,
            })
            .sum(),
        _ => 0,
    }
}

/// Upstream estimateTokens: the conservative chars/4 heuristic per message.
pub fn estimate_tokens(msg: &Value) -> u64 {
    let chars = match msg.get("role").and_then(Value::as_str).unwrap_or("") {
        "system" => {
            let mut chars = content_chars(msg.get("content").unwrap_or(&Value::Null));
            if let Some(tools) = msg.get("toolsAdded") {
                chars += tools.to_string().chars().count() as u64;
            }
            chars
        }
        "user" | "toolResult" | "custom" | "compactionSummary" => {
            content_chars(msg.get("content").unwrap_or(&Value::Null))
        }
        "assistant" => {
            let mut chars = 0u64;
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                for b in blocks {
                    match b.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            chars += b
                                .get("text")
                                .and_then(Value::as_str)
                                .map(|t| t.chars().count() as u64)
                                .unwrap_or(0)
                        }
                        "thinking" => {
                            chars += b
                                .get("thinking")
                                .and_then(Value::as_str)
                                .map(|t| t.chars().count() as u64)
                                .unwrap_or(0)
                        }
                        "toolCall" => {
                            chars += b
                                .get("name")
                                .and_then(Value::as_str)
                                .map(|n| n.chars().count() as u64)
                                .unwrap_or(0);
                            // pi-rust session files carry the arguments as `input`
                            // (upstream LLM shape: `arguments`).
                            if let Some(args) = b.get("arguments").or_else(|| b.get("input")) {
                                chars += args.to_string().chars().count() as u64;
                            }
                        }
                        _ => {}
                    }
                }
            }
            chars
        }
        _ => 0,
    };
    chars.div_ceil(4)
}

/// Upstream calculateContextTokens for one assistant message's usage;
/// aborted/error and all-zero usages are skipped (no valid usage data).
fn assistant_usage_tokens(m: &Value) -> Option<u64> {
    if m.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if m.get("stopReason")
        .and_then(Value::as_str)
        .is_some_and(|s| s == "aborted" || s == "error")
    {
        return None;
    }
    let u = m.get("usage")?;
    let tokens = u
        .get("totalTokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            u.get("input").and_then(Value::as_u64).unwrap_or(0)
                + u.get("output").and_then(Value::as_u64).unwrap_or(0)
                + u.get("cacheRead").and_then(Value::as_u64).unwrap_or(0)
                + u.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0)
        });
    (tokens > 0).then_some(tokens)
}

/// Upstream estimateContextTokens: the last valid assistant usage plus the
/// estimate of every message after it (all messages when there is no usage).
pub fn estimate_context_tokens(messages: &[Value]) -> u64 {
    let mut last_usage: Option<(usize, u64)> = None;
    for (i, m) in messages.iter().enumerate() {
        if let Some(u) = assistant_usage_tokens(m) {
            last_usage = Some((i, u));
        }
    }
    match last_usage {
        Some((i, usage_tokens)) => {
            usage_tokens + messages[i + 1..].iter().map(estimate_tokens).sum::<u64>()
        }
        None => messages.iter().map(estimate_tokens).sum(),
    }
}

/// Upstream shouldCompact: contextTokens > contextWindow - reserveTokens.
pub fn should_compact(context_tokens: u64, context_window: u64, reserve_tokens: u64) -> bool {
    // Upstream: `contextTokens > contextWindow - reserveTokens` (JS numbers:
    // a negative threshold means "always compact"); mirror with i64.
    context_tokens as i64 > context_window as i64 - reserve_tokens as i64
}

/// The AgentMessage of a `message` entry (None for non-message entries).
/// A `custom_message` entry (the extension custom message, the
/// `append_custom_message` writer) projects the in-memory `role: "custom"`
/// message reconstructed from the entry-level `customType`/`content`/
/// `display` — the SAME message the writer joins into the transcript, so
/// a resumed session keeps the custom message in the LLM context (the
/// writer's stated intent; `convert_to_llm` turns it into a user
/// message). `custom` entries (extension state, e.g. plan-mode) are state,
/// not messages: None — the discrimination is on the entry TYPE (plus the
/// writer's `content` field), never a broad "not a message".
fn entry_message(entry: &Value) -> Option<Value> {
    match entry.get("type").and_then(Value::as_str) {
        Some("message") => entry.get("message").cloned(),
        Some("custom_message") => {
            // The `append_custom_message` writer always stores `content`;
            // an entry without it (the `append_message` fallback shape,
            // which carries the message object, not content) stays
            // unprojected, exactly as before this fix.
            let content = entry.get("content")?;
            Some(json!({
                "role": "custom",
                "customType": entry.get("customType").cloned().unwrap_or(Value::Null),
                "content": content,
                "display": entry.get("display").cloned().unwrap_or(Value::Null),
                "timestamp": entry.get("timestamp").cloned().unwrap_or(Value::Null),
            }))
        }
        _ => None,
    }
}

/// Upstream isCutPointMessage: user-like or assistant messages are cut
/// points; toolResult never is (it must follow its tool call). pi-rust v0
/// stores only user/assistant/toolResult messages.
fn is_cut_point(msg: &Value) -> bool {
    matches!(
        msg.get("role").and_then(Value::as_str),
        Some("user") | Some("assistant")
    )
}

/// Upstream isTurnStartMessage for pi-rust roles: a user message.
fn is_turn_start(msg: &Value) -> bool {
    msg.get("role").and_then(Value::as_str) == Some("user")
}

/// Upstream CutPointResult (findCutPoint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CutPoint {
    /// Index of the first entry to keep.
    pub first_kept_index: usize,
    /// Index of the user message that starts the turn being split (None when
    /// not splitting).
    pub turn_start_index: Option<usize>,
    /// Whether the cut splits a turn (cut point is not a user message).
    pub is_split_turn: bool,
}

/// Upstream findCutPoint: walk backwards from the newest, accumulating
/// estimated message sizes until keep_recent_tokens is met; cut at the
/// closest valid cut point at or after that entry (never a tool result; an
/// assistant with tool calls keeps its results). Adjacent context-invisible
/// metadata entries are included in the kept range.
pub fn find_cut_point(
    entries: &[Value],
    start: usize,
    end: usize,
    keep_recent_tokens: u64,
) -> CutPoint {
    let cut_points: Vec<usize> = (start..end)
        .filter(|&i| entry_message(entries.get(i).unwrap()).is_some_and(|m| is_cut_point(&m)))
        .collect();
    if cut_points.is_empty() {
        return CutPoint {
            first_kept_index: start,
            turn_start_index: None,
            is_split_turn: false,
        };
    }

    let mut accumulated = 0u64;
    let mut cut_index = cut_points[0];
    for i in (start..end).rev() {
        let tokens = entry_message(&entries[i])
            .map(|m| estimate_tokens(&m))
            .unwrap_or(0);
        if tokens == 0 {
            continue;
        }
        accumulated += tokens;
        if accumulated >= keep_recent_tokens {
            cut_index = cut_points
                .iter()
                .copied()
                .find(|&c| c >= i)
                .unwrap_or(*cut_points.last().unwrap());
            break;
        }
    }

    while cut_index > start {
        let prev = &entries[cut_index - 1];
        if prev.get("type").and_then(Value::as_str) == Some("compaction")
            || entry_message(prev).is_some()
        {
            break;
        }
        cut_index -= 1;
    }

    let starts_turn = entry_message(&entries[cut_index]).is_some_and(|m| is_turn_start(&m));
    let turn_start_index = if starts_turn {
        None
    } else {
        (start..=cut_index)
            .rev()
            .find(|&i| entry_message(&entries[i]).is_some_and(|m| is_turn_start(&m)))
    };
    CutPoint {
        first_kept_index: cut_index,
        turn_start_index,
        is_split_turn: !starts_turn && turn_start_index.is_some(),
    }
}

/// Upstream CompactionPreparation reduced to what the v0 core needs (the
/// split-turn TURN_PREFIX summary is a documented v0 non-goal).
#[derive(Debug, Clone)]
pub struct CompactionPreparation {
    /// Id of the first entry to keep.
    pub first_kept_entry_id: String,
    /// The AgentMessage JSON about to be summarized and discarded.
    pub messages_to_summarize: Vec<Value>,
    pub tokens_before: u64,
    /// Summary from the previous compaction entry (iterative update).
    pub previous_summary: Option<String>,
    /// E5S5 slice 1: the `/compact [instructions]` argument (upstream
    /// `customInstructions` — appended to the summarization prompt).
    pub custom_instructions: Option<String>,
}

/// Upstream prepareCompaction over the session entry path. The cut domain is
/// the previous compaction's kept tail plus everything after that compaction;
/// a split-turn cut snaps back to the turn start (v0: no TURN_PREFIX summary,
/// so a turn is never half-kept). None when the session ends at a compaction
/// or there is nothing to summarize.
pub fn prepare_compaction(
    entries: &[Value],
    system_message: &Value,
    keep_recent_tokens: u64,
) -> Option<CompactionPreparation> {
    let last = entries.last()?;
    if last.get("type").and_then(Value::as_str) == Some("compaction") {
        return None; // already compacted (upstream: "Already compacted")
    }
    let compaction_idx = entries
        .iter()
        .rposition(|e| e.get("type").and_then(Value::as_str) == Some("compaction"));
    let (domain_start, previous_summary) = match compaction_idx {
        Some(ci) => {
            let first_kept = entries[ci]
                .get("firstKeptEntryId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let start = entries[..ci]
                .iter()
                .position(|e| e.get("id").and_then(Value::as_str) == Some(first_kept))
                .unwrap_or(0);
            (
                start,
                Some(
                    entries[ci]
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ),
            )
        }
        None => (0, None),
    };
    let domain: Vec<Value> = match compaction_idx {
        Some(ci) => entries[domain_start..ci]
            .iter()
            .chain(entries[ci + 1..].iter())
            .cloned()
            .collect(),
        None => entries.to_vec(),
    };
    // Upstream estimateProjectedContextTokens over the projected context:
    // the system message once, plus the projected transcript.
    let mut convo = vec![system_message.clone()];
    convo.extend(project_messages(entries));
    let tokens_before = estimate_context_tokens(&convo);

    let cut = find_cut_point(&domain, 0, domain.len(), keep_recent_tokens);
    let first_kept = if cut.is_split_turn {
        // v0 non-goal: the split-turn TURN_PREFIX summary — keep the whole turn.
        cut.turn_start_index
            .expect("is_split_turn requires a turn start")
    } else {
        cut.first_kept_index
    };
    let first_kept_entry_id = domain[first_kept]
        .get("id")
        .and_then(Value::as_str)?
        .to_string();
    let messages_to_summarize: Vec<Value> = domain[..first_kept]
        .iter()
        .filter_map(entry_message)
        .filter(|m| m.get("role").and_then(Value::as_str) != Some("system"))
        .collect();
    if messages_to_summarize.is_empty() {
        return None; // nothing to compact (session too small)
    }
    Some(CompactionPreparation {
        first_kept_entry_id,
        messages_to_summarize,
        tokens_before,
        previous_summary,
        custom_instructions: None,
    })
}

/// Upstream contentText: text blocks joined with `separator`.
fn content_text(content: &Value, separator: &str) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(separator),
        _ => String::new(),
    }
}

/// Upstream truncateForSummary: head + "[... N more characters truncated]".
fn truncate_for_summary(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!(
        "{head}\n\n[... {} more characters truncated]",
        total - max_chars
    )
}

/// Upstream serializeConversation: [User] / [Assistant] / [Assistant tool
/// calls] / [Tool result] lines; tool results truncated to 2000 chars;
/// thinking omitted. shortcut: tool-call argument keys serialize sorted
/// (serde_json BTreeMap), not in insertion order — cosmetic for multi-arg tools.
pub fn serialize_conversation(messages: &[Value]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for m in messages {
        match m.get("role").and_then(Value::as_str).unwrap_or("") {
            "user" => {
                let text = content_text(m.get("content").unwrap_or(&Value::Null), "");
                if !text.is_empty() {
                    parts.push(format!("[User]: {text}"));
                }
            }
            "assistant" => {
                let blocks = m
                    .get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut tool_calls: Vec<String> = Vec::new();
                for b in &blocks {
                    if b.get("type").and_then(Value::as_str) == Some("toolCall") {
                        let name = b.get("name").and_then(Value::as_str).unwrap_or_default();
                        let args = b
                            .get("arguments")
                            .cloned()
                            .or_else(|| b.get("input").cloned())
                            .unwrap_or_else(|| json!({}));
                        let args_str = match args {
                            Value::Object(map) => map
                                .iter()
                                .map(|(k, v)| format!("{k}={}", v))
                                .collect::<Vec<_>>()
                                .join(", "),
                            other => other.to_string(),
                        };
                        tool_calls.push(format!("{name}({args_str})"));
                    }
                }
                if blocks
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                {
                    parts.push(format!(
                        "[Assistant]: {}",
                        content_text(m.get("content").unwrap_or(&Value::Null), "\n")
                    ));
                }
                if !tool_calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", tool_calls.join("; ")));
                }
            }
            "toolResult" => {
                let text = content_text(m.get("content").unwrap_or(&Value::Null), "");
                if !text.is_empty() {
                    parts.push(format!(
                        "[Tool result]: {}",
                        truncate_for_summary(&text, TOOL_RESULT_MAX_CHARS)
                    ));
                }
            }
            _ => {}
        }
    }
    parts.join("\n\n")
}

/// The upstream buildContextEntries projection as messages: the newest
/// compaction entry becomes one compactionSummary message, followed by the
/// messages of the kept range (firstKeptEntryId .. compaction, inclusive of
/// the first kept entry) and all entries after the compaction. Entries before
/// the kept range are summarized away. An older compaction entry inside the
/// kept range contributes nothing (upstream: only the newest at index 0
/// contributes its checkpoint). Applies to fresh runs AND resume-from-file.
pub fn project_messages(entries: &[Value]) -> Vec<Value> {
    let Some(compaction_idx) = entries
        .iter()
        .rposition(|e| e.get("type").and_then(Value::as_str) == Some("compaction"))
    else {
        return entries.iter().filter_map(entry_message).collect();
    };
    let compaction = &entries[compaction_idx];
    let first_kept = compaction
        .get("firstKeptEntryId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut out: Vec<Value> = vec![json!({
        "role": "compactionSummary",
        "content": [{"type": "text", "text": compaction.get("summary").and_then(Value::as_str).unwrap_or_default()}],
        "timestamp": compaction.get("timestamp").cloned().unwrap_or(Value::Null),
    })];
    let mut found_first_kept = false;
    for e in &entries[..compaction_idx] {
        if e.get("id").and_then(Value::as_str) == Some(first_kept) {
            found_first_kept = true;
        }
        if found_first_kept {
            if let Some(m) = entry_message(e) {
                out.push(m.clone());
            }
        }
    }
    for e in &entries[compaction_idx + 1..] {
        if let Some(m) = entry_message(e) {
            out.push(m.clone());
        }
    }
    out
}

/// Upstream `generateId` (session-manager.ts): an 8-char hex id,
/// collision-checked, falling back to the full UUID.
fn migrate_entry_id(taken: &mut std::collections::HashSet<String>) -> String {
    for _ in 0..100 {
        let full = uuid::Uuid::new_v4().simple().to_string();
        let id = &full[..8];
        if taken.insert(id.to_string()) {
            return id.to_string();
        }
    }
    uuid::Uuid::new_v4().simple().to_string()
}

/// Upstream `migrateV1ToV2`/`migrateV2ToV3`/`migrateToCurrentVersion`
/// (session-manager.ts; `session-format.md` §Session Version): bring a
/// pre-v3 file up to v3 in place. v1 — a linear entry sequence; the header
/// may omit `version` (upstream `header?.version ?? 1`): assign the
/// `id`/`parentId` chain and map a compaction's `firstKeptEntryIndex`
/// (the file position of the first kept entry) to `firstKeptEntryId`. v2 —
/// the `id`/`parentId` tree: rename the `hookMessage` role to `custom`.
/// The header ends up `version: 3`. Returns true when anything was
/// migrated (the caller rewrites the file — upstream `_loadEntries` does
/// the rewrite on load, so the store is v3-only again).
fn migrate_to_v3(header: &mut Value, entries: &mut [Value]) -> bool {
    let version = header.get("version").and_then(Value::as_u64).unwrap_or(1);
    if version >= 3 {
        return false;
    }
    if version < 2 {
        // v1 → v2: the linear sequence becomes the id/parentId chain.
        let mut taken = std::collections::HashSet::new();
        let mut prev: Option<String> = None;
        for e in entries.iter_mut() {
            if e.get("type").and_then(Value::as_str) == Some("session") {
                continue;
            }
            let id = migrate_entry_id(&mut taken);
            e["id"] = json!(id.clone());
            e["parentId"] = json!(prev.clone());
            prev = Some(id);
        }
        // Compactions: firstKeptEntryIndex is the position of the first
        // kept entry in the FULL file (header = position 0 — upstream
        // indexes entries including the header; the slice here holds the
        // rest, so position N is entry N-1). All ids are assigned by now.
        // A target of the session header (position 0) gets no
        // firstKeptEntryId (upstream skips it); the index is dropped
        // either way.
        let relocations: Vec<(usize, Option<String>)> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.get("type").and_then(Value::as_str) == Some("compaction"))
            .filter_map(|(i, e)| {
                e.get("firstKeptEntryIndex")
                    .and_then(Value::as_u64)
                    .map(|idx| {
                        let target_id = (idx > 0)
                            .then(|| {
                                entries
                                    .get((idx - 1) as usize)
                                    .filter(|t| {
                                        t.get("type").and_then(Value::as_str) != Some("session")
                                    })
                                    .and_then(|t| t.get("id").and_then(Value::as_str))
                                    .map(str::to_string)
                            })
                            .flatten();
                        (i, target_id)
                    })
            })
            .collect();
        for (i, target_id) in relocations {
            if let Some(id) = target_id {
                entries[i]["firstKeptEntryId"] = json!(id);
            }
            if let Some(obj) = entries[i].as_object_mut() {
                obj.remove("firstKeptEntryIndex");
            }
        }
    }
    // v2 → v3: the hookMessage role becomes custom.
    for e in entries.iter_mut() {
        let Some(msg) = e.get_mut("message") else {
            continue;
        };
        if msg.get("role").and_then(Value::as_str) == Some("hookMessage") {
            msg["role"] = json!("custom");
        }
    }
    header["version"] = json!(3);
    true
}

impl Session {
    /// Creates a NEW session file (writes the v3 header). Parent dirs are
    /// created.
    pub fn create(path: PathBuf, cwd: &str) -> Result<Self> {
        Self::create_id(path, cwd, &uuid::Uuid::new_v4().to_string())
    }

    /// `create` with an explicit session id (E5S12: `--session-id`,
    /// upstream `SessionManager.create(cwd, sessionDir, { id })` — the id
    /// also lands in the file name, `${timestamp}_${id}.jsonl`).
    pub fn create_id(path: PathBuf, cwd: &str, id: &str) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("opening session file {}", path.display()))?;
        let header = json!({"type":"session","version":3,"id":id,"timestamp":now_iso(),"cwd":cwd});
        let inner = Inner {
            name: None,
            entries: Vec::new(),
            messages: Vec::new(),
            leaf_id: None,
            file: Some(file),
        };
        let s = Self {
            path: Mutex::new(path),
            id: Mutex::new(id.to_string()),
            cwd: Mutex::new(cwd.to_string()),
            parent_session: Mutex::new(None),
            inner: Mutex::new(inner),
        };
        {
            let mut inner = s.inner.lock().unwrap();
            if let Some(f) = inner.file.as_mut() {
                Inner::write_line(f, &header);
            }
        }
        Ok(s)
    }

    /// E5S12 (`--no-session`): an in-memory session (upstream
    /// `SessionManager.inMemory`) — no file is ever written; the header's
    /// fields live only in memory (the path is the `:memory:` sentinel).
    pub fn in_memory(cwd: &str, id: &str) -> Self {
        let s = Self {
            path: Mutex::new(PathBuf::from(MEMORY_SENTINEL)),
            id: Mutex::new(id.to_string()),
            cwd: Mutex::new(cwd.to_string()),
            parent_session: Mutex::new(None),
            inner: Mutex::new(Inner {
                name: None,
                entries: Vec::new(),
                messages: Vec::new(),
                leaf_id: None,
                file: None,
            }),
        };
        s
    }

    /// True when this session is the `--no-session` in-memory session
    /// (the [`MEMORY_SENTINEL`] path — no file is ever written for it).
    pub fn is_in_memory(&self) -> bool {
        self.path.lock().unwrap().as_path() == Path::new(MEMORY_SENTINEL)
    }

    /// Loads an existing session file (v3 header + entries), resuming at the
    /// leaf of the entry tree. Pre-v3 files (v1/v2) are auto-migrated to v3
    /// on load (upstream `_loadEntries`: the migrated file is rewritten in
    /// place, so the store is v3-only again); a `version > 3` header is
    /// rejected with a typed error.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading session file {}", path.display()))?;
        let mut lines = raw.lines();
        let first = lines.next().context("session file is empty")?;
        let mut header: Value =
            serde_json::from_str(first).with_context(|| "session header is not valid JSON")?;
        if header.get("type").and_then(Value::as_str) != Some("session") {
            bail!(
                "{} is not a session file (missing session header)",
                path.display()
            );
        }
        let version = header.get("version").and_then(Value::as_u64).unwrap_or(1); // v1 headers may omit the field (upstream `?? 1`)
        if version > 3 {
            bail!(
                "unsupported session version {} in {}",
                version,
                path.display()
            );
        }
        let id = header
            .get("id")
            .and_then(Value::as_str)
            .context("header has no id")?
            .to_string();
        let cwd = header
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let parent_session = header
            .get("parentSession")
            .and_then(Value::as_str)
            .map(str::to_string);

        let mut entries: Vec<Value> = Vec::new();
        for (n, line) in lines.enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let e: Value = serde_json::from_str(line).with_context(|| {
                format!("line {} of {} is not valid JSON", n + 2, path.display())
            })?;
            entries.push(e);
        }
        if migrate_to_v3(&mut header, &mut entries) {
            // Upstream rewrites the file in place when a migration ran,
            // so the store is v3-only again from here on.
            let mut out = String::new();
            out.push_str(
                &serde_json::to_string(&header)
                    .with_context(|| "serializing the migrated header")?,
            );
            out.push('\n');
            for e in &entries {
                out.push_str(
                    &serde_json::to_string(e).with_context(|| "serializing a migrated entry")?,
                );
                out.push('\n');
            }
            std::fs::write(path, out).with_context(|| {
                format!("rewriting the migrated session file {}", path.display())
            })?;
        }
        // Follow the leaf chain back to the root (handles branches; linear
        // files are the common case).
        let by_id: std::collections::HashMap<String, Value> = entries
            .iter()
            .filter_map(|e| {
                e.get("id")
                    .and_then(Value::as_str)
                    .map(|i| (i.to_string(), e.clone()))
            })
            .collect();
        let mut cur: Option<String> = entries
            .last()
            .and_then(|e| e.get("id").and_then(Value::as_str))
            .map(str::to_string);
        let mut chain: Vec<Value> = Vec::new();
        while let Some(cid) = cur {
            let e = by_id
                .get(&cid)
                .with_context(|| format!("session entry references unknown parent: {cid}"))?
                .clone();
            let next = e
                .get("parentId")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(str::to_string);
            chain.push(e);
            cur = next;
        }
        chain.reverse();
        let mut name: Option<String> = None;
        for e in &chain {
            if e.get("type").and_then(Value::as_str) == Some("session_info") {
                // An empty name explicitly clears the title (upstream
                // getSessionName: `name?.trim() || undefined`).
                name = e
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|n| !n.is_empty());
            }
        }
        // WP-704: the transcript is the compaction-aware projection (a pi
        // file with compaction entries loads the way upstream
        // buildContextEntries projects it).
        let messages = project_messages(&chain);

        let file = OpenOptions::new()
            .append(true)
            .open(path)
            .with_context(|| format!("reopening session file {}", path.display()))?;
        let leaf_id = chain
            .last()
            .and_then(|e| e.get("id").and_then(Value::as_str))
            .map(str::to_string);
        let inner = Inner {
            name,
            entries,
            messages,
            leaf_id,
            file: Some(file),
        };
        Ok(Self {
            path: Mutex::new(path.to_path_buf()),
            id: Mutex::new(id),
            cwd: Mutex::new(cwd),
            parent_session: Mutex::new(parent_session),
            inner: Mutex::new(inner),
        })
    }

    /// Creates a fork of an existing session: a NEW file (new id) whose
    /// header carries `parentSession` = the original id, with all original
    /// entries copied. The original file is not touched.
    /// WP-609: replace this session's identity and file with the one at
    /// `path` (runtime resume from the TUI session picker). The previous
    /// file is left untouched; the in-memory name/entries of the loaded
    /// file take over.
    pub fn resume_from(&self, path: &Path) -> Result<()> {
        let next = Self::load(path)?;
        let mut inner = self.inner.lock().unwrap();
        let mut next_inner = next.inner.lock().unwrap();
        inner.name = next_inner.name.clone();
        inner.entries = std::mem::take(&mut next_inner.entries);
        inner.messages = std::mem::take(&mut next_inner.messages);
        inner.leaf_id = next_inner.leaf_id.clone();
        inner.file = Some(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(next.path.lock().unwrap().clone())
                .with_context(|| format!("opening session file {}", path.display()))?,
        );
        drop(inner);
        *self.path.lock().unwrap() = next.path.lock().unwrap().clone();
        *self.id.lock().unwrap() = next.id.lock().unwrap().clone();
        *self.cwd.lock().unwrap() = next.cwd.lock().unwrap().clone();
        *self.parent_session.lock().unwrap() = next.parent_session.lock().unwrap().clone();
        Ok(())
    }

    /// Creates a fork of an existing session: a NEW file (new id) whose
    /// entries copy the source. `id` (E5S12: `--fork` + `--session-id`,
    /// upstream cli.md: "Combine it with `--fork` to choose the new ID")
    /// picks the fork's session id; `None` generates a uuid.
    pub fn fork(old_path: &Path, new_path: &Path, id: Option<&str>) -> Result<Self> {
        let raw = std::fs::read_to_string(old_path)
            .with_context(|| format!("reading session file {}", old_path.display()))?;
        let mut lines = raw.lines();
        let first = lines.next().context("session file is empty")?;
        let header: Value =
            serde_json::from_str(first).context("fork source has no JSON header")?;
        if header.get("type").and_then(Value::as_str) != Some("session") {
            bail!(
                "{} is not a v3 session file — cannot fork",
                old_path.display()
            );
        }
        let old_id = header
            .get("id")
            .and_then(Value::as_str)
            .context("fork source has no id")?;
        let cwd = header
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(parent) = new_path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(new_path)
            .with_context(|| format!("opening fork target {}", new_path.display()))?;
        let new_id = id
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let h = json!({"type":"session","version":3,"id":new_id,"timestamp":now_iso(),
            "cwd":cwd,"parentSession":old_id});
        writeln!(file, "{}", h).context("writing fork header")?;
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            writeln!(file, "{line}").context("writing fork entries")?;
        }
        file.flush().ok();
        drop(file);
        Self::load(new_path)
    }

    pub fn append_message(&self, msg: &Value) -> String {
        self.inner.lock().unwrap().append_message(msg)
    }

    /// WP-610: the first JSON line of the session file (the header) —
    /// leading blank lines are skipped (upstream json mode writes it first).
    pub fn header(&self) -> Option<Value> {
        let path = self.path.lock().unwrap().clone();
        let raw = std::fs::read_to_string(&path).ok()?;
        for line in raw.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            return serde_json::from_str(t).ok();
        }
        None
    }

    /// Persists a sidecar `session_append_entry` payload as a `custom` entry.
    pub fn append_entry(&self, entry: Value) {
        self.inner.lock().unwrap().append_entry(entry);
    }

    /// WP-1216: persist an extension custom message (upstream
    /// `sendMessage`/`sendUserMessage` with `customType`) as a
    /// `custom_message` entry (the upstream shape: entry-level
    /// `customType`/`content`/`display`) and join the transcript as a
    /// `role: "custom"` message — it participates in the LLM context of
    /// later runs (`convert_to_llm` turns it into a user message) and in
    /// the `agent_end` `messages` of the runs that follow.
    pub fn append_custom_message(
        &self,
        custom_type: &str,
        content: Vec<Value>,
        display: bool,
    ) -> String {
        self.inner
            .lock()
            .unwrap()
            .append_custom_message(custom_type, content, display)
    }

    pub fn set_name(&self, name: Option<String>) {
        self.inner.lock().unwrap().set_name(name);
    }

    pub fn set_thinking_level(&self, level: &str) {
        self.inner.lock().unwrap().set_thinking_level(level);
    }

    pub fn set_model(&self, provider: &str, model: &str) {
        self.inner.lock().unwrap().set_model(provider, model);
    }

    pub fn set_usage(&self, usage: &crate::model::Usage, cost_usd: f64) {
        self.inner.lock().unwrap().set_usage(usage, cost_usd);
    }

    /// WP-704: persist a compaction (upstream CompactionEntry shape) and
    /// re-project the transcript. Returns the entry id.
    #[allow(clippy::too_many_arguments)]
    pub fn append_compaction(
        &self,
        reason: &str,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: u64,
        usage: Option<&crate::model::Usage>,
        from_hook: bool,
        system_message: Option<&Value>,
    ) -> String {
        self.inner.lock().unwrap().append_compaction(
            reason,
            summary,
            first_kept_entry_id,
            tokens_before,
            usage,
            from_hook,
            system_message,
        )
    }

    /// WP-704: the session entry path (root→leaf order) — compaction
    /// preparation and the projection work on this slice.
    pub fn entries(&self) -> Vec<Value> {
        self.inner.lock().unwrap().entries.clone()
    }

    pub fn transcript(&self) -> Vec<Value> {
        self.inner.lock().unwrap().messages.clone()
    }

    /// Full session for the final transcript event (pi-rust event payload,
    /// not the file format).
    pub fn dump(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        json!({"id":self.id.lock().unwrap().clone(),"cwd":self.cwd.lock().unwrap().clone(),"parentSession":self.parent_session.lock().unwrap().clone(),
            "name":inner.name,"entries":inner.entries,"messages":inner.messages,
            "file":self.path.lock().unwrap().to_string_lossy()})
    }

    /// The session id (the bash tool's `PI_SESSION_ID`, E5S21).
    pub fn id(&self) -> String {
        self.id.lock().unwrap().clone()
    }

    /// The session file path (the bash tool's `PI_SESSION_FILE`, E5S21).
    pub fn path(&self) -> std::path::PathBuf {
        self.path.lock().unwrap().clone()
    }

    /// The current session display name (the latest `session_info` entry
    /// on the loaded chain; None when unset or cleared).
    pub fn name(&self) -> Option<String> {
        self.inner.lock().unwrap().name.clone()
    }

    /// The current leaf entry id (the tip of the active branch; None for an
    /// empty session).
    pub fn leaf_id(&self) -> Option<String> {
        self.inner.lock().unwrap().leaf_id.clone()
    }

    /// The active branch: the entry path root → current leaf (append
    /// order). Empty for an empty session. Test-facing API (the TUI
    /// renders `tree_rows_marked` instead).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn chain(&self) -> Vec<Value> {
        let inner = self.inner.lock().unwrap();
        chain_from_leaf(&inner.entries, &inner.leaf_id).unwrap_or_default()
    }

    /// Upstream `SessionManager.branch()`: move the leaf pointer to an
    /// existing entry (the next append becomes its child — a new branch;
    /// existing entries are untouched). The in-memory transcript re-
    /// projects to the root → leaf path.
    pub fn branch_to(&self, entry_id: &str) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if !inner
            .entries
            .iter()
            .any(|e| e.get("id").and_then(Value::as_str) == Some(entry_id))
        {
            bail!("Entry {entry_id} not found");
        }
        inner.leaf_id = Some(entry_id.to_string());
        inner.messages = project_messages(&chain_from_leaf(&inner.entries, &inner.leaf_id)?);
        Ok(())
    }

    /// Upstream `SessionManager.getTree()`: the entry tree as an array of
    /// root nodes, each `{entry, children}` (children recursive). Roots
    /// are entries with a null/empty/self parent plus orphans (broken
    /// parent chain — upstream treats them as roots). Children are sorted
    /// by timestamp (oldest first, upstream order).
    pub fn tree(&self) -> Vec<Value> {
        let entries = self.inner.lock().unwrap().entries.clone();
        let n = entries.len();
        let idx: std::collections::HashMap<String, usize> = entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                e.get("id")
                    .and_then(Value::as_str)
                    .map(|s| (s.to_string(), i))
            })
            .collect();
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut roots: Vec<usize> = Vec::new();
        for (i, e) in entries.iter().enumerate() {
            let parent = e
                .get("parentId")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty());
            match parent.and_then(|p| idx.get(p).copied()) {
                None => roots.push(i),
                Some(p) if p == i => roots.push(i),
                Some(p) => children[p].push(i),
            }
        }
        // Sort children by timestamp (upstream: iterative, oldest first).
        let ts = |i: usize| {
            entries[i]
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or("")
        };
        let mut stack = roots.clone();
        while let Some(i) = stack.pop() {
            let mut ch = std::mem::take(&mut children[i]);
            ch.sort_by_key(|j| ts(*j));
            stack.extend(ch.iter().copied());
            children[i] = ch;
        }
        tree_nodes(&roots, &entries, &children)
    }

    /// Upstream `createBranchedSession` (the `/fork` file half): a NEW
    /// session file in the current file's directory — new id, header
    /// `parentSession` = this session's id (the pi-rust fork convention,
    /// WP-305) — with the entries being the active path root → `at` (entry
    /// ids kept; `None` = no entries, a fresh session under the parent —
    /// upstream's fork-from-first-message case). The original file is not
    /// touched. The caller takes over with `resume_from`.
    pub fn branched_session(&self, at: Option<&str>) -> Result<PathBuf> {
        let entries = self.inner.lock().unwrap().entries.clone();
        let chain = match at {
            Some(target) => chain_from_leaf(&entries, &Some(target.to_string()))?,
            None => Vec::new(),
        };
        self.write_sibling_session(&chain)
    }

    /// The `/clone` file half: a whole-copy sibling session — same header
    /// convention as `branched_session`, ALL entries (entry ids kept). v0
    /// divergence: upstream's clone copies only the active path; pi-rust
    /// copies the whole tree (abandoned branches travel with it — the leaf
    /// and the active path are identical).
    pub fn cloned_session(&self) -> Result<PathBuf> {
        let entries = self.inner.lock().unwrap().entries.clone();
        self.write_sibling_session(&entries)
    }

    /// Shared writer for branched/cloned siblings: a new
    /// `<ts>_<new-id>.jsonl` in the current file's directory.
    fn write_sibling_session(&self, chain: &[Value]) -> Result<PathBuf> {
        let (old_path, old_id, cwd) = (
            self.path.lock().unwrap().clone(),
            self.id.lock().unwrap().clone(),
            self.cwd.lock().unwrap().clone(),
        );
        let dir = old_path
            .parent()
            .context("session file has no parent dir")?;
        std::fs::create_dir_all(dir).ok();
        let ts = now_iso().replace(':', "-");
        let new_path = dir.join(format!("{ts}_{}.jsonl", uuid::Uuid::new_v4()));
        let new_id = uuid::Uuid::new_v4().to_string();
        let header = json!({"type":"session","version":3,"id":new_id,"timestamp":now_iso(),"cwd":cwd,"parentSession":old_id});
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&new_path)
            .with_context(|| format!("opening branched session {}", new_path.display()))?;
        writeln!(file, "{}", header).context("writing branched session header")?;
        for e in chain {
            writeln!(file, "{}", e).context("writing branched session entries")?;
        }
        file.flush().ok();
        Ok(new_path)
    }
}

/// Recursive node build for `Session::tree` (a free fn — closures cannot
/// be recursive).
fn tree_node(i: usize, entries: &[Value], children: &[Vec<usize>]) -> Value {
    json!({"entry": entries[i].clone(),
        "children": children[i].iter().map(|j| tree_node(*j, entries, children)).collect::<Vec<_>>()})
}

fn tree_nodes(roots: &[usize], entries: &[Value], children: &[Vec<usize>]) -> Vec<Value> {
    roots
        .iter()
        .map(|i| tree_node(*i, entries, children))
        .collect()
}

/// Upstream `SessionManager.getBranch`: follow the leaf chain back to the
/// root over append-ordered `entries`. Error on a broken chain (an entry
/// referencing an unknown parent — `load` rejects such files).
fn chain_from_leaf(entries: &[Value], leaf: &Option<String>) -> Result<Vec<Value>> {
    let by_id: std::collections::HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| e.get("id").and_then(Value::as_str).map(|s| (s, i)))
        .collect();
    let mut cur = leaf.clone();
    let mut chain: Vec<Value> = Vec::new();
    while let Some(cid) = cur {
        let i = by_id
            .get(cid.as_str())
            .copied()
            .with_context(|| format!("session entry references unknown parent: {cid}"))?;
        let next = entries[i]
            .get("parentId")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_string);
        chain.push(entries[i].clone());
        cur = next;
    }
    chain.reverse();
    Ok(chain)
}

/// One transcript/tree line for a session entry (upstream TreeSelector row:
/// role + first text line, metadata entries get a short label).
pub fn entry_label(e: &Value) -> String {
    let label = match e.get("type").and_then(Value::as_str) {
        Some("message") => {
            let m = e.get("message").unwrap_or(&Value::Null);
            let role = m.get("role").and_then(Value::as_str).unwrap_or("?");
            let full = extract_text(m);
            let text = full.lines().next().unwrap_or("");
            let mut short: String = text.chars().take(60).collect();
            if text.chars().count() > 60 {
                short.push('…');
            }
            if short.is_empty() {
                role.to_string()
            } else {
                format!("{role}: {short}")
            }
        }
        Some("custom_message") => {
            format!(
                "custom: {}",
                e.get("customType").and_then(Value::as_str).unwrap_or("?")
            )
        }
        Some("compaction") => format!(
            "compaction: {}",
            e.get("reason")
                .and_then(Value::as_str)
                .unwrap_or("threshold")
        ),
        Some("branch_summary") => "branch summary".into(),
        Some("session_info") => e
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .map(|n| format!("name: {n}"))
            .unwrap_or_else(|| "name: (cleared)".into()),
        Some("model_change") => format!(
            "model: {}/{}",
            e.get("provider").and_then(Value::as_str).unwrap_or("?"),
            e.get("modelId").and_then(Value::as_str).unwrap_or("?")
        ),
        Some("thinking_level_change") => {
            format!(
                "thinking: {}",
                e.get("thinkingLevel")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
            )
        }
        Some("usage") => "usage".into(),
        Some("custom") => {
            format!(
                "custom: {}",
                e.get("customType").and_then(Value::as_str).unwrap_or("?")
            )
        }
        _ => "entry".into(),
    };
    label
}

/// Flat tree rows for the `/tree` transcript print and the TUI tree
/// picker: (entry id, depth, label), parents before children in
/// timestamp order (the `tree()` order).
pub fn tree_rows(tree: &[Value]) -> Vec<(String, usize, String)> {
    fn walk(node: &Value, depth: usize, out: &mut Vec<(String, usize, String)>) {
        let id = node["entry"]["id"].as_str().unwrap_or_default().to_string();
        out.push((id, depth, entry_label(&node["entry"])));
        if let Some(children) = node["children"].as_array() {
            for c in children {
                walk(c, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    for root in tree {
        walk(root, 0, &mut out);
    }
    out
}

/// Tree rows with the current-leaf marker (upstream TreeSelector's `●`
/// current-branch mark): (entry id, row text) — the `/tree` TUI picker
/// rows and the transcript print both render them.
pub fn tree_rows_marked(tree: &[Value], leaf_id: Option<&str>) -> Vec<(String, String)> {
    tree_rows(tree)
        .into_iter()
        .map(|(id, depth, label)| {
            let marker = if Some(id.as_str()) == leaf_id {
                "● "
            } else {
                "   "
            };
            (
                id,
                format!("{:width$}{marker}{label}", "", width = depth * 2),
            )
        })
        .collect()
}

/// Upstream `getSessionStats` aggregates: counted over ALL session entries
/// (append order, every branch — upstream `getEntries()`), so totals
/// reflect what the file records.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EntryStats {
    pub user_messages: u64,
    pub assistant_messages: u64,
    pub tool_results: u64,
    pub total_messages: u64,
    pub tool_calls: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f64,
}

fn add_usage_to(s: &mut EntryStats, u: Option<&Value>) {
    let Some(u) = u else { return };
    s.input += u.get("input").and_then(Value::as_u64).unwrap_or(0);
    s.output += u.get("output").and_then(Value::as_u64).unwrap_or(0);
    s.cache_read += u.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
    s.cache_write += u.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
}

/// The upstream `getSessionStats` message/token/cost scan over the raw
/// entry list (agent.rs adds the session identity + contextUsage).
///
/// Tokens: message usage (assistant, toolResult) + compaction/
/// branch-summary usage — the upstream sources. pi-rust ALSO writes a
/// per-turn `usage` entry holding the same tokens (its cost ledger), so
/// counting those too would double-count; upstream's `usage` entries come
/// from the cache warmer, which pi-rust does not have.
/// Cost: the per-turn `usage` entries' `costUsd` — the only place pi-rust
/// stores a cost (assistant message usage carries no cost field).
pub fn entry_stats(entries: &[Value]) -> EntryStats {
    let mut s = EntryStats::default();
    for e in entries {
        match e.get("type").and_then(Value::as_str) {
            Some("message") => {
                s.total_messages += 1;
                let m = e.get("message").unwrap_or(&Value::Null);
                match m.get("role").and_then(Value::as_str) {
                    Some("user") => s.user_messages += 1,
                    Some("toolResult") => {
                        s.tool_results += 1;
                        add_usage_to(&mut s, m.get("usage"));
                    }
                    Some("assistant") => {
                        s.assistant_messages += 1;
                        if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                            s.tool_calls += blocks
                                .iter()
                                .filter(|c| {
                                    c.get("type").and_then(Value::as_str) == Some("toolCall")
                                })
                                .count() as u64;
                        }
                        add_usage_to(&mut s, m.get("usage"));
                    }
                    _ => {}
                }
            }
            Some("compaction") | Some("branch_summary") => {
                add_usage_to(&mut s, e.get("usage"));
            }
            _ => {}
        }
    }
    for e in entries
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("usage"))
    {
        s.cost += e.get("costUsd").and_then(Value::as_f64).unwrap_or(0.0);
    }
    s
}

/// Extracts the text of a user message (string or text-block content).
pub fn extract_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// One session file under `<agentDir>/sessions/` (the shared source for
/// `--list-sessions` and the TUI session picker, WP-609).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub path: PathBuf,
    pub id: String,
    pub name: Option<String>,
    pub cwd: String,
    pub parent_session: Option<String>,
    pub updated: Option<String>,
    pub entries: usize,
}

/// Lists session files under `<agentDir>/sessions/` (recursive), most
/// recently modified first. Unreadable/unparseable files are skipped
/// (kept for the default-dir call sites without a settings `sessionDir`).
#[allow(dead_code)]
pub fn list(agent_dir: &Path) -> Vec<SessionInfo> {
    list_roots(&[agent_dir.join("sessions")])
}

/// E5S21: list across explicit roots — the default `<agentDir>/sessions`
/// plus a settings/flag `sessionDir` (its files sit directly in it, the
/// upstream flat layout). Absent/missing roots are skipped.
pub fn list_roots(roots: &[std::path::PathBuf]) -> Vec<SessionInfo> {
    let mut files = Vec::new();
    for root in roots {
        if root.exists() {
            collect_session_files(root, &mut files);
        }
    }
    let mut out = Vec::new();
    for f in &files {
        let Ok(raw) = std::fs::read_to_string(f) else {
            continue;
        };
        let Some(first) = raw.lines().next() else {
            continue;
        };
        let Ok(h) = serde_json::from_str::<Value>(first) else {
            continue;
        };
        if h.get("type").and_then(Value::as_str) != Some("session") {
            continue;
        }
        let id = h
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let cwd = h
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let parent_session = h
            .get("parentSession")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut name: Option<String> = None;
        let mut entries = 0usize;
        for line in raw.lines().skip(1) {
            if line.trim().is_empty() {
                continue;
            }
            entries += 1;
            if let Ok(e) = serde_json::from_str::<Value>(line) {
                if e.get("type").and_then(Value::as_str) == Some("session_info") {
                    name = e.get("name").and_then(Value::as_str).map(str::to_string);
                }
            }
        }
        let updated = std::fs::metadata(f)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| iso_from_secs(d.as_secs()));
        out.push(SessionInfo {
            path: f.clone(),
            id,
            name,
            cwd,
            parent_session,
            updated,
            entries,
        });
    }
    out.sort_by(|a, b| b.path.cmp(&a.path)); // most recently modified first (path-embedded timestamp, as before)
    out
}

fn collect_session_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_session_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WP-609: resume_from swaps identity + file in place; appends after
    /// the resume land in the NEW file, the old file stays untouched.
    #[test]
    fn resume_from_swaps_file_and_identity() {
        let dir = std::env::temp_dir().join(format!("pi-rust-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.jsonl");
        let b = dir.join("b.jsonl");
        let s = Session::create(a.clone(), "/w").unwrap();
        let other = Session::create(b.clone(), "/other").unwrap();
        other.append_message(&json!({"role":"user","content":"from-b","timestamp":"t"}));
        let old_id = s.id.lock().unwrap().clone();
        let new_id = other.id.lock().unwrap().clone();
        s.resume_from(&b).unwrap();
        assert_eq!(s.id.lock().unwrap().as_str(), new_id);
        assert_ne!(s.id.lock().unwrap().as_str(), old_id);
        assert_eq!(s.cwd.lock().unwrap().as_str(), "/other");
        // The resumed transcript is visible through the same handle.
        let t = s.transcript();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0]["content"], "from-b");
        // Appends now land in file b.
        s.append_message(&json!({"role":"user","content":"after","timestamp":"t2"}));
        let b_lines = std::fs::read_to_string(&b).unwrap().lines().count();
        let a_lines = std::fs::read_to_string(&a).unwrap().lines().count();
        assert_eq!(a_lines, 1, "old file untouched (header only)");
        assert!(b_lines >= 3, "new file gets the append: {b_lines}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-sess-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn user(text: &str) -> Value {
        json!({"role":"user","content":[{"type":"text","text":text}],"timestamp":"2025-01-01T00:00:00.000Z"})
    }
    fn assistant(text: &str) -> Value {
        json!({"role":"assistant","content":[{"type":"text","text":text}],"api":"fake","provider":"fake",
            "model":"fake","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
            "stopReason":"stop","timestamp":"2025-01-01T00:00:01.000Z"})
    }

    #[test]
    fn creates_v3_header_and_entry_chain() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path.clone(), "/work/demo").unwrap();
        let id1 = s.append_message(&user("hi"));
        let _id2 = s.append_message(&assistant("hello"));
        s.set_name(Some("n".into()));
        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        let h: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(h["type"], "session");
        assert_eq!(h["version"], 3);
        assert_eq!(h["cwd"], "/work/demo");
        assert_eq!(h["id"], s.id.lock().unwrap().clone());
        let e1: Value = serde_json::from_str(lines[1]).unwrap();
        let e2: Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(e1["type"], "message");
        assert!(e1["parentId"].is_null(), "first entry has no parent: {e1}");
        assert_eq!(e2["parentId"], id1, "chain: e2.parentId == e1.id");
        assert_eq!(e2["message"]["role"], "assistant");
        let e3: Value = serde_json::from_str(lines[3]).unwrap();
        assert_eq!(e3["type"], "session_info");
        assert_eq!(e3["name"], "n");
        assert!(
            lines[0].contains("timestamp"),
            "ISO timestamps present: {e1}"
        );
    }

    #[test]
    fn round_trip_load_rebuilds_transcript_and_name() {
        let d = tmpdir();
        let path = d.join("rt.jsonl");
        {
            let s = Session::create(path.clone(), "/work/rt").unwrap();
            s.append_message(&user("a"));
            s.append_entry(json!({"customType":"my-ext","data":{"x":1}}));
            s.append_message(&assistant("b"));
            s.set_name(Some("named".into()));
        }
        let s = Session::load(&path).unwrap();
        assert_eq!(s.id.lock().unwrap().clone(), {
            let h: Value = serde_json::from_str(
                std::fs::read_to_string(&path)
                    .unwrap()
                    .lines()
                    .next()
                    .unwrap(),
            )
            .unwrap();
            h["id"].as_str().unwrap().to_string()
        });
        assert_eq!(s.transcript().len(), 2);
        assert_eq!(s.transcript()[0]["role"], "user");
        assert_eq!(s.transcript()[1]["role"], "assistant");
        let dump = s.dump();
        assert_eq!(dump["entries"].as_array().unwrap().len(), 4);
        // Appending after resume continues the chain from the leaf.
        let new_id = s.append_message(&user("c"));
        let raw = std::fs::read_to_string(&path).unwrap();
        let last: Value = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
        assert_eq!(last["id"], new_id);
        let prev: Value = serde_json::from_str(raw.lines().nth(4).unwrap()).unwrap();
        assert_eq!(last["parentId"], prev["id"]);
    }

    #[test]
    fn golden_upstream_shaped_file_loads() {
        // Hand-written in the documented upstream v3 shapes (incl. toolCall
        // with `input` and a custom entry), as pi would have written it.
        let d = tmpdir();
        let path = d.join("golden.jsonl");
        let content = "\
{\"type\":\"session\",\"version\":3,\"id\":\"ses-1\",\"timestamp\":\"2025-03-01T10:00:00.000Z\",\"cwd\":\"/home/user/proj\"}
{\"type\":\"message\",\"id\":\"e1\",\"parentId\":null,\"timestamp\":\"2025-03-01T10:00:01.000Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"use the tool\"}],\"timestamp\":\"2025-03-01T10:00:01.000Z\"}}
{\"type\":\"message\",\"id\":\"e2\",\"parentId\":\"e1\",\"timestamp\":\"2025-03-01T10:00:02.000Z\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"calling\"},{\"type\":\"toolCall\",\"id\":\"tc1\",\"name\":\"bash\",\"input\":{\"command\":\"ls\"}}],\"api\":\"openai-completions\",\"provider\":\"openai\",\"model\":\"gpt-4o\",\"usage\":{\"input\":10,\"output\":5,\"cacheRead\":0,\"cacheWrite\":0},\"stopReason\":\"toolUse\",\"timestamp\":\"2025-03-01T10:00:02.000Z\"}}
{\"type\":\"message\",\"id\":\"e3\",\"parentId\":\"e2\",\"timestamp\":\"2025-03-01T10:00:03.000Z\",\"message\":{\"role\":\"toolResult\",\"toolCallId\":\"tc1\",\"toolName\":\"bash\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],\"isError\":false,\"timestamp\":\"2025-03-01T10:00:03.000Z\"}}
{\"type\":\"custom\",\"id\":\"e4\",\"parentId\":\"e3\",\"timestamp\":\"2025-03-01T10:00:04.000Z\",\"customType\":\"my-ext\",\"data\":{\"k\":1}}
{\"type\":\"session_info\",\"id\":\"e5\",\"parentId\":\"e4\",\"timestamp\":\"2025-03-01T10:00:05.000Z\",\"name\":\"golden\"}
";
        std::fs::write(&path, content).unwrap();
        let s = Session::load(&path).unwrap();
        assert_eq!(s.id.lock().unwrap().as_str(), "ses-1");
        assert_eq!(s.cwd.lock().unwrap().as_str(), "/home/user/proj");
        assert_eq!(s.transcript().len(), 3, "user + assistant + toolResult");
        let a = &s.transcript()[1];
        assert_eq!(a["content"][1]["type"], "toolCall");
        assert_eq!(a["content"][1]["input"]["command"], "ls");
        let dump = s.dump();
        assert_eq!(dump["entries"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn v0_file_rejected_with_typed_error() {
        let d = tmpdir();
        let path = d.join("v0.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"user\",\"id\":\"e1\",\"timestamp\":1,\"text\":\"x\"}\n",
        )
        .unwrap();
        let err = Session::load(&path).unwrap_err().to_string();
        assert!(err.contains("not a session file"), "{err}");
    }

    #[test]
    fn encode_cwd_matches_upstream() {
        assert_eq!(encode_cwd("/home/user/proj"), "--home-user-proj--");
        assert_eq!(encode_cwd("relative/x"), "--relative-x--");
    }
}

#[cfg(test)]
mod wp704_tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-wp704-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn msg_entry(id: &str, parent: Option<&str>, role: &str, text: &str) -> Value {
        json!({"type":"message","id":id,"parentId":parent,"timestamp":"t","message":{
            "role":role,"content":[{"type":"text","text":text}],"timestamp":"t"}})
    }

    #[test]
    fn estimate_tokens_uses_chars_div_4() {
        assert_eq!(
            estimate_tokens(&json!({"role":"user","content":[{"type":"text","text":"abcd"}]})),
            1
        );
        assert_eq!(
            estimate_tokens(&json!({"role":"user","content":[{"type":"text","text":"abcde"}]})),
            2,
            "ceil(chars/4)"
        );
        // An image block counts as 4800 chars (1200 tokens).
        assert_eq!(
            estimate_tokens(
                &json!({"role":"user","content":[{"type":"image","mimeType":"image/png","data":"x"}]})
            ),
            1200
        );
        // assistant: text + thinking + toolCall (name + args JSON).
        let a = json!({"role":"assistant","content":[
            {"type":"text","text":"ab"},
            {"type":"thinking","thinking":"cd"},
            {"type":"toolCall","id":"t","name":"bash","input":{"command":"ls"}}
        ]});
        assert_eq!(estimate_tokens(&a), 6, "2+2+4+15=23 -> 6");
        // system: content + toolsAdded JSON length.
        let s = json!({"role":"system","content":"abcd","toolsAdded":[{"name":"bash"}]});
        assert_eq!(estimate_tokens(&s), 6, "4+17=21 -> 6");
        // compactionSummary counts the summary text; unknown roles are 0.
        assert_eq!(
            estimate_tokens(
                &json!({"role":"compactionSummary","content":[{"type":"text","text":"abcd"}]})
            ),
            1
        );
        assert_eq!(estimate_tokens(&json!({"role":"weird"})), 0);
    }

    #[test]
    fn estimate_context_tokens_uses_last_valid_assistant_usage() {
        let user = || json!({"role":"user","content":[{"type":"text","text":"abcd"}]}); // 1 token
        let assistant = |usage: Value, stop: &str| json!({"role":"assistant","content":[{"type":"text","text":"abcd"}],"usage":usage,"stopReason":stop});
        let zero = json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0});
        // No (or zero) usage: plain sum of estimates.
        assert_eq!(
            estimate_context_tokens(&[user(), assistant(zero.clone(), "stop")]),
            2
        );
        // Valid usage: usage tokens + the estimate of the trailing message.
        assert_eq!(
            estimate_context_tokens(&[
                user(),
                assistant(
                    json!({"input":10,"output":2,"cacheRead":0,"cacheWrite":0}),
                    "stop"
                ),
                user()
            ]),
            13
        );
        // totalTokens wins; error/aborted usages are invalid.
        assert_eq!(
            estimate_context_tokens(&[assistant(json!({"totalTokens":7}), "stop"), user()]),
            8
        );
        assert_eq!(
            estimate_context_tokens(&[
                assistant(
                    json!({"input":50,"output":0,"cacheRead":0,"cacheWrite":0}),
                    "error"
                ),
                user()
            ]),
            2
        );
        assert_eq!(
            estimate_context_tokens(&[
                assistant(
                    json!({"input":50,"output":0,"cacheRead":0,"cacheWrite":0}),
                    "aborted"
                ),
                user()
            ]),
            2
        );
    }

    #[test]
    fn should_compact_threshold_boundary() {
        assert!(should_compact(1101, 1500, 400));
        assert!(!should_compact(1100, 1500, 400), "strictly greater");
        assert!(
            should_compact(0, 100, 300),
            "reserve > window saturates to 0"
        );
    }

    #[test]
    fn find_cut_point_semantics() {
        let u1 = msg_entry("u1", None, "user", "u1");
        let a1 = json!({"type":"message","id":"a1","parentId":"u1","timestamp":"t","message":{
            "role":"assistant","content":[{"type":"toolCall","id":"t1","name":"bash","input":{"command":"echo hi"}}],"timestamp":"t"}});
        let tr1 = json!({"type":"message","id":"tr1","parentId":"a1","timestamp":"t","message":{
            "role":"toolResult","toolCallId":"t1","toolName":"bash","content":[{"type":"text","text":"x".repeat(1000)}],"isError":false,"timestamp":"t"}});
        let u2 = msg_entry("u2", Some("tr1"), "user", "u2");
        let a2 = msg_entry("a2", Some("u2"), "assistant", "a2");
        let entries = vec![u1.clone(), a1.clone(), tr1.clone(), u2.clone(), a2.clone()];

        // keep=0: the walk lands on a2 (assistant) — a split turn at u2.
        let cut = find_cut_point(&entries, 0, 5, 0);
        assert_eq!(
            cut,
            CutPoint {
                first_kept_index: 4,
                turn_start_index: Some(3),
                is_split_turn: true
            }
        );

        // A budget met at the tool result keeps the NEXT cut point (u2); the
        // tool pair before it is summarized together, never split.
        let cut = find_cut_point(&entries, 0, 5, 250);
        assert_eq!(
            cut,
            CutPoint {
                first_kept_index: 3,
                turn_start_index: None,
                is_split_turn: false
            }
        );

        // A big budget keeps from the first cut point.
        assert_eq!(
            find_cut_point(&entries, 0, 5, 10_000),
            CutPoint {
                first_kept_index: 0,
                turn_start_index: None,
                is_split_turn: false
            }
        );

        // An assistant with tool calls keeps its result (no user before it:
        // not a split turn, the result is kept with the call).
        let pair = vec![a1.clone(), tr1.clone()];
        assert_eq!(
            find_cut_point(&pair, 0, 2, 0),
            CutPoint {
                first_kept_index: 0,
                turn_start_index: None,
                is_split_turn: false
            }
        );

        // No cut points (only a tool result): keep from the start.
        assert_eq!(
            find_cut_point(std::slice::from_ref(&tr1), 0, 1, 0),
            CutPoint {
                first_kept_index: 0,
                turn_start_index: None,
                is_split_turn: false
            }
        );

        // Adjacent context-invisible metadata entries are included in the kept range.
        let custom = json!({"type":"custom","id":"c1","parentId":"u1","timestamp":"t","customType":"x","data":{}});
        let entries = vec![u1.clone(), custom, u2.clone()];
        assert_eq!(
            find_cut_point(&entries, 0, 3, 0),
            CutPoint {
                first_kept_index: 1,
                turn_start_index: Some(0),
                is_split_turn: true
            }
        );
    }

    #[test]
    fn prepare_compaction_domain_and_snap() {
        let system = json!({"role":"system","content":"abcd"});
        let u1 = msg_entry("u1", None, "user", &"x".repeat(400));
        let a1 = msg_entry("a1", Some("u1"), "assistant", "ok");
        let u2 = msg_entry("u2", Some("a1"), "user", "next");
        let a2 = msg_entry("a2", Some("u2"), "assistant", "four");
        let comp = json!({"type":"compaction","id":"c1","parentId":"u2","timestamp":"t","summary":"S","firstKeptEntryId":"u2","tokensBefore":1});
        let u3 = msg_entry("u3", Some("c1"), "user", "after");
        let a3 = msg_entry("a3", Some("u3"), "assistant", "done");

        // Fresh: everything before the last turn is summarized.
        let pre = prepare_compaction(&[u1.clone(), a1.clone(), u2.clone()], &system, 0)
            .expect("prepares");
        assert_eq!(pre.first_kept_entry_id, "u2");
        assert_eq!(pre.messages_to_summarize.len(), 2);
        assert!(pre.tokens_before > 0);
        assert!(pre.previous_summary.is_none());

        // Single-turn session: nothing to summarize.
        assert!(prepare_compaction(std::slice::from_ref(&u2), &system, 0).is_none());
        // Last entry is a compaction: already compacted.
        assert!(prepare_compaction(&[u1.clone(), a1.clone(), comp.clone()], &system, 0).is_none());
        // A previous compaction: domain = kept tail + after; previous summary carried;
        // a split cut snaps to the turn start (v0: no TURN_PREFIX).
        let pre = prepare_compaction(
            &[
                u1.clone(),
                a1.clone(),
                u2.clone(),
                comp.clone(),
                a2.clone(),
                u3.clone(),
                a3.clone(),
            ],
            &system,
            0,
        )
        .expect("prepares after a compaction");
        assert_eq!(pre.previous_summary.as_deref(), Some("S"));
        assert_eq!(pre.first_kept_entry_id, "u3");
        let ids: Vec<&str> = pre
            .messages_to_summarize
            .iter()
            .map(|m| {
                m.get("content")
                    .and_then(Value::as_array)
                    .unwrap()
                    .first()
                    .unwrap()
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap()
            })
            .collect();
        assert_eq!(
            ids,
            vec!["next", "four"],
            "the kept tail + the turn before the new user turn"
        );
    }

    #[test]
    fn serialize_conversation_shape_truncation_and_thinking_omitted() {
        let long = "y".repeat(2500);
        let msgs = vec![
            json!({"role":"user","content":[{"type":"text","text":"hello"}]}),
            json!({"role":"assistant","content":[
                {"type":"thinking","thinking":"secret reasoning"},
                {"type":"text","text":"hi there"},
                {"type":"toolCall","id":"t","name":"bash","input":{"command":"ls -la"}}
            ]}),
            json!({"role":"toolResult","toolCallId":"t","toolName":"bash","content":[{"type":"text","text":long}],"isError":false}),
        ];
        let out = serialize_conversation(&msgs);
        let expected = format!(
            "[User]: hello\n\n[Assistant]: hi there\n\n[Assistant tool calls]: bash(command=\"ls -la\")\n\n[Tool result]: {}\n\n[... 500 more characters truncated]",
            "y".repeat(2000)
        );
        assert_eq!(out, expected);
        assert!(!out.contains("secret reasoning"), "thinking omitted");
        // No text at all: only the tool call line.
        let calls_only = json!({"role":"assistant","content":[{"type":"toolCall","id":"t2","name":"bash","input":{"command":"ls -la"}}]});
        assert_eq!(
            serialize_conversation(&[calls_only]),
            "[Assistant tool calls]: bash(command=\"ls -la\")"
        );
    }

    #[test]
    fn project_messages_fresh_and_compacted() {
        let u1 = msg_entry("u1", None, "user", "one");
        let a1 = msg_entry("a1", Some("u1"), "assistant", "two");
        let u2 = msg_entry("u2", Some("a1"), "user", "three");
        let a2 = msg_entry("a2", Some("u2"), "assistant", "four");
        let comp = json!({"type":"compaction","id":"c1","parentId":"a2","timestamp":"t","summary":"SUMMARY","firstKeptEntryId":"u2","tokensBefore":42});
        let u3 = msg_entry("u3", Some("c1"), "user", "five");

        // Fresh: every message, in order.
        let p = project_messages(&[u1.clone(), a1.clone(), u2.clone()]);
        assert_eq!(
            p,
            [
                u1["message"].clone(),
                a1["message"].clone(),
                u2["message"].clone()
            ]
        );

        // Compacted: summary + kept (u2, a2) + after (u3).
        let p = project_messages(&[
            u1.clone(),
            a1.clone(),
            u2.clone(),
            a2.clone(),
            comp.clone(),
            u3.clone(),
        ]);
        assert_eq!(p.len(), 4);
        assert_eq!(p[0]["role"], "compactionSummary");
        assert_eq!(p[0]["content"][0]["text"], "SUMMARY");
        assert_eq!(p[1]["content"][0]["text"], "three");
        assert_eq!(p[2]["content"][0]["text"], "four");
        assert_eq!(p[3]["content"][0]["text"], "five");
        let all = p.iter().map(|m| m.to_string()).collect::<Vec<_>>().join("");
        assert!(
            !all.contains("one") && !all.contains("two"),
            "summarized messages projected out: {all}"
        );

        // An older compaction inside the kept range contributes nothing.
        let comp_old = json!({"type":"compaction","id":"c0","parentId":"u1","timestamp":"t","summary":"OLD","firstKeptEntryId":"a1","tokensBefore":1});
        let p = project_messages(&[
            u1.clone(),
            comp_old.clone(),
            u2.clone(),
            a2.clone(),
            comp.clone(),
            u3.clone(),
        ]);
        let all = p.iter().map(|m| m.to_string()).collect::<Vec<_>>().join("");
        assert_eq!(p.len(), 4, "{p:?}");
        assert!(
            !all.contains("OLD"),
            "older compaction contributes nothing: {all}"
        );

        // A missing firstKeptEntryId keeps nothing before the compaction.
        let comp_bad = json!({"type":"compaction","id":"c1","parentId":"a2","timestamp":"t","summary":"S","firstKeptEntryId":"nope","tokensBefore":1});
        let p = project_messages(&[u1.clone(), a1.clone(), comp_bad.clone(), u3.clone()]);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0]["role"], "compactionSummary");
        assert_eq!(p[1]["content"][0]["text"], "five");
    }

    #[test]
    fn append_compaction_entry_shape_and_projection() {
        let d = tmpdir();
        let path = d.join("comp.jsonl");
        let s = Session::create(path.clone(), "/work/comp").unwrap();
        let _id_u2 = s.append_message(
            &msg_entry("x", None, "user", "keep me")
                .get("message")
                .cloned()
                .unwrap(),
        );
        let leaf_id = s.append_message(
            &msg_entry("x", None, "assistant", "drop me")
                .get("message")
                .cloned()
                .unwrap(),
        );
        let entries = s.entries();
        let u2_id = entries[0]
            .get("id")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        let system = json!({"role":"system","content":"sys","toolsAdded":[],"timestamp":1});
        let entry_id =
            s.append_compaction("threshold", "SUM", &u2_id, 77, None, false, Some(&system));
        let file = std::fs::read_to_string(&path).unwrap();
        let last: Value = serde_json::from_str(file.lines().last().unwrap()).unwrap();
        assert_eq!(last["type"], "compaction");
        assert_eq!(last["id"], entry_id);
        assert_eq!(last["parentId"], leaf_id, "child of the previous leaf");
        assert_eq!(last["summary"], "SUM");
        assert_eq!(last["firstKeptEntryId"], u2_id);
        assert_eq!(last["tokensBefore"], 77);
        assert!(
            last.get("fromHook").is_none(),
            "core compaction: no fromHook"
        );
        assert!(last.get("usage").is_none(), "zero usage: omitted");
        assert_eq!(last["systemMessage"]["content"], "sys");
        // fromHook + usage are written when given.
        let s2 = Session::create(d.join("comp2.jsonl"), "/work/comp").unwrap();
        let e2 = s2.entries()[..0].len(); // no entries: firstKept = the new entry id
        let _ = e2;
        let u = crate::model::Usage {
            input: 3,
            output: 4,
            cache_read: 0,
            cache_write: 0,
        };
        let entry_id = s2.append_compaction("manual", "S", "abc", 1, Some(&u), true, None);
        let file = std::fs::read_to_string(d.join("comp2.jsonl")).unwrap();
        let last: Value = serde_json::from_str(file.lines().last().unwrap()).unwrap();
        assert_eq!(last["fromHook"], json!(true));
        assert_eq!(
            last["usage"],
            json!({"input":3,"output":4,"cacheRead":0,"cacheWrite":0})
        );
        assert!(last.get("systemMessage").is_none());
        assert!(
            !last["id"].as_str().unwrap().is_empty() && last["id"].as_str().unwrap() != "abc",
            "firstKeptEntryId is stored verbatim"
        );
        let _ = entry_id;
        // The transcript is re-projected: compactionSummary + the kept range
        // (from firstKeptEntryId to the compaction, inclusive).
        let t = s.transcript();
        assert_eq!(t.len(), 3, "{t:?}");
        assert_eq!(t[0]["role"], "compactionSummary");
        assert_eq!(t[1]["content"][0]["text"], "keep me");
        assert_eq!(t[2]["content"][0]["text"], "drop me");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod wp1216_tests {
    use super::*;

    /// WP-1216 bug fix 1: a `custom_message` entry (the extension custom
    /// message, `append_custom_message`) must project into the RESUME
    /// transcript as the in-memory `role: "custom"` message — the SAME
    /// shape the writer joins into the live transcript (the entry's
    /// `customType`/`content`/`display`), so a resumed run keeps it in
    /// the LLM context (`convert_to_llm` turns it into a user message).
    /// The `custom` STATE entry (plan-mode `appendEntry`) projects
    /// nothing — the discrimination is exact (entry type + the
    /// writer's `content` field), not "everything that's not a
    /// message".
    #[test]
    fn custom_message_projects_into_the_resume_transcript() {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-wp1216-sess-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let path = d.join("s.jsonl");
        {
            let s = Session::create(path.clone(), "/w").unwrap();
            s.append_message(&json!({"role":"user","content":"hi","timestamp":"t1"}));
            s.append_custom_message(
                "plan-mode-context",
                vec![json!({"type":"text","text":"[PLAN MODE ACTIVE]"})],
                false,
            );
            // Plan-mode STATE (appendEntry) — must NOT be projected.
            s.append_entry(json!({"customType":"plan-mode","data":{"enabled":true}}));
            s.append_message(&json!({"role":"assistant","content":"ok","timestamp":"t2"}));
            // The live transcript (the writer's join) — the resumed
            // projection must match it.
            let live = s.transcript();
            assert_eq!(live.len(), 3, "{live:?}");
            assert_eq!(live[1]["role"], "custom");
            assert_eq!(live[1]["customType"], "plan-mode-context");
        }
        let r = Session::load(&path).unwrap();
        let t = r.transcript();
        assert_eq!(t.len(), 3, "the custom message survives the resume: {t:?}");
        assert_eq!(t[0]["role"], "user");
        assert_eq!(t[1]["role"], "custom");
        assert_eq!(t[1]["customType"], "plan-mode-context");
        assert_eq!(
            t[1]["content"],
            json!([{"type":"text","text":"[PLAN MODE ACTIVE]"}])
        );
        assert_eq!(t[1]["display"], false);
        assert!(t[1].get("timestamp").is_some(), "{:?}", t[1]);
        assert_eq!(t[2]["role"], "assistant");
        // No roleless / state message slipped in (the plan-mode `custom`
        // entry projected nothing).
        assert!(
            t.iter()
                .all(|m| m.get("role").and_then(Value::as_str).is_some()),
            "{t:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The projection discrimination is on the entry TYPE: only `message`
    /// and `custom_message` (with the writer's `content` field) project;
    /// the `append_message` fallback shape (`message` field, no
    /// `content`), `custom` state entries and session metadata stay
    /// unprojected — exactly as before the fix.
    #[test]
    fn entry_message_discrimination_is_exact() {
        let entries: Vec<Value> = vec![
            json!({"type":"message","id":"e1","parentId":"","timestamp":"t","message":{"role":"user","content":"u"}}),
            json!({"type":"custom_message","id":"e2","parentId":"e1","timestamp":"t","customType":"x","content":[{"type":"text","text":"c"}],"display":true}),
            json!({"type":"custom_message","id":"e3","parentId":"e2","timestamp":"t","customType":"pi-rust","role":"weird","message":{"role":"weird","content":"w"}}),
            json!({"type":"custom","id":"e4","parentId":"e3","timestamp":"t","customType":"plan-mode","data":{"enabled":true}}),
            json!({"type":"session_info","id":"e5","parentId":"e4","timestamp":"t","name":"n"}),
        ];
        let projected = project_messages(&entries);
        assert_eq!(projected.len(), 2, "{projected:?}");
        assert_eq!(projected[0]["role"], "user");
        assert_eq!(projected[1]["role"], "custom");
        assert_eq!(projected[1]["customType"], "x");
        assert_eq!(projected[1]["display"], true);
        assert_eq!(projected[1]["content"], json!([{"type":"text","text":"c"}]));
    }
}

// WP4a (E5S5 slice 2): the session navigation + stats primitives.
#[cfg(test)]
mod wp4a_tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-wp4a-sess-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn user(text: &str) -> Value {
        json!({"role":"user","content":text,"timestamp":"t"})
    }
    fn assistant(text: &str) -> Value {
        json!({"role":"assistant","content":[{"type":"text","text":text}],"timestamp":"t"})
    }

    /// `set_name`: upstream `appendSessionInfo` sanitization (newline runs
    /// → single space, trim), persistence as a `session_info` entry, the
    /// `name()` accessor, and reload survival. An empty (whitespace-only)
    /// name clears the title.
    #[test]
    fn set_name_sanitizes_persists_and_reloads() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path.clone(), "/w").unwrap();
        assert_eq!(s.name(), None);

        s.append_message(&user("hi"));
        // Upstream regex `/[\r\n]+/g → " ": newline runs become ONE space,
        // but surrounding spaces survive — "my" + " " + "  session" keeps
        // its inner gap. Trim removes the ends only.
        s.set_name(Some("  my\n\n  session\r\nname ".to_string()));
        assert_eq!(s.name().as_deref(), Some("my   session name"));

        // The sanitized form is what lands in the file (upstream
        // appendSessionInfo) — reload keeps it.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"name\":\"my   session name\""), "{raw:?}");
        let r = Session::load(&path).unwrap();
        assert_eq!(r.name().as_deref(), Some("my   session name"));

        // Whitespace-only clears the title (the stored name trims empty).
        s.set_name(Some("   ".to_string()));
        assert_eq!(s.name(), None);
        let r2 = Session::load(&path).unwrap();
        assert_eq!(r2.name(), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `branch_to`: the leaf moves to the entry (upstream
    /// `SessionManager.branch()`), the transcript re-projects to the
    /// root → entry path, and the NEXT APPEND becomes the entry's child —
    /// a new branch, the old entries untouched (the v3 tree stays whole).
    #[test]
    fn branch_to_moves_leaf_and_next_append_branches() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path.clone(), "/w").unwrap();
        let _u1 = s.append_message(&user("one"));
        let a1 = s.append_message(&assistant("A1"));
        let u2 = s.append_message(&user("two"));
        let a2 = s.append_message(&assistant("A2"));
        assert_eq!(s.leaf_id().as_deref(), Some(a2.as_str()));

        s.branch_to(&a1).unwrap();
        assert_eq!(s.leaf_id().as_deref(), Some(a1.as_str()));
        // Re-projection: the transcript is now root → a1 only.
        let t = s.transcript();
        assert_eq!(t.len(), 2, "{t:?}");
        assert_eq!(t[1]["content"][0]["text"], "A1");

        // The next append hangs off a1 — a sibling of the old u2.
        let u3 = s.append_message(&user("three"));
        let entries = s.entries();
        let e3 = entries.iter().find(|e| e["id"] == u3).unwrap();
        assert_eq!(e3["parentId"], a1);
        let e2 = entries.iter().find(|e| e["id"] == u2).unwrap();
        assert_eq!(e2["parentId"], a1, "the old branch is untouched");
        // The chain root → new leaf skips the abandoned u2/a2.
        let chain = s.chain();
        let ids: Vec<&Value> = chain.iter().map(|e| &e["id"]).collect();
        assert_eq!(ids.len(), 3, "{ids:?}");

        // Reload: leaf follows the last-written chain (u3), the tree
        // keeps both branches.
        let r = Session::load(&path).unwrap();
        assert_eq!(r.leaf_id().as_deref(), Some(u3.as_str()));
        let tree = r.tree();
        assert_eq!(tree.len(), 1, "one root: {tree:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `branched_session(at)` — the `/fork` file half (upstream
    /// `createBranchedSession`): a NEW file in the same dir, header
    /// `parentSession` = the old id, entries = the active path root → `at`
    /// (inclusive). The original file is untouched.
    #[test]
    fn branched_session_forks_up_to_the_entry() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path.clone(), "/w").unwrap();
        let u1 = s.append_message(&user("one"));
        let _a1 = s.append_message(&assistant("A1"));
        let _u2 = s.append_message(&user("two"));
        let old_id = s.id();
        let old_entries = s.entries().len();

        let fork_path = s.branched_session(Some(&u1)).unwrap();
        assert_ne!(fork_path, path);
        assert!(fork_path.starts_with(&d));

        let raw = std::fs::read_to_string(&fork_path).unwrap();
        let lines: Vec<Value> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // Header + exactly the root → u1 path (u1 inclusive).
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0]["type"], "session");
        assert_eq!(lines[0]["parentSession"], old_id);
        assert_eq!(lines[1]["id"], u1);

        // Original file untouched.
        assert_eq!(Session::load(&path).unwrap().entries().len(), old_entries);

        // Loading the fork resumes at the fork point.
        let f = Session::load(&fork_path).unwrap();
        assert_eq!(f.leaf_id().as_deref(), Some(u1.as_str()));
        assert_eq!(
            f.parent_session.lock().unwrap().clone(),
            Some(old_id.clone())
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `branched_session(None)` — the fork-from-first-message case
    /// (upstream: a fresh session under the parent, no entries).
    #[test]
    fn branched_session_none_is_a_fresh_session_under_the_parent() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path.clone(), "/w").unwrap();
        s.append_message(&user("one"));
        let old_id = s.id();

        let p = s.branched_session(None).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 1, "header only: {raw:?}");
        let header: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(header["parentSession"], old_id);

        let f = Session::load(&p).unwrap();
        assert_eq!(f.entries().len(), 0);
        assert_eq!(f.leaf_id(), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `cloned_session` — the `/clone` file half: a whole-copy sibling
    /// (v0 divergence: the whole tree, not just the active path) with the
    /// same header convention.
    #[test]
    fn cloned_session_copies_the_whole_tree() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path.clone(), "/w").unwrap();
        let u1 = s.append_message(&user("one"));
        s.append_message(&assistant("A1"));
        // A side branch so the clone must carry the abandoned entries too.
        s.append_message(&user("two"));
        s.branch_to(&u1).unwrap();
        s.append_message(&assistant("A1-alt"));
        let total = s.entries().len();
        let old_id = s.id();
        let old_leaf = s.leaf_id().clone();

        let clone_path = s.cloned_session().unwrap();
        assert_ne!(clone_path, path);
        let c = Session::load(&clone_path).unwrap();
        assert_eq!(c.entries().len(), total, "whole tree copied");
        assert_eq!(c.leaf_id(), old_leaf);
        assert_eq!(
            c.parent_session.lock().unwrap().clone(),
            Some(old_id.clone())
        );
        // Original untouched.
        assert_eq!(s.entries().len(), total);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `tree` + `tree_rows_marked` (upstream `getTree` + the TreeSelector
    /// current-branch marker): `{entry, children}` nodes, roots first,
    /// children timestamp-sorted, the leaf's row carries `●`.
    #[test]
    fn tree_shape_rows_and_leaf_marker() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path.clone(), "/w").unwrap();
        let u1 = s.append_message(&user("one"));
        let a1 = s.append_message(&assistant("A1"));
        s.append_message(&user("two"));
        s.branch_to(&u1).unwrap();
        let b1 = s.append_message(&assistant("A1-alt"));

        let tree = s.tree();
        assert_eq!(tree.len(), 1, "one root: {tree:?}");
        assert_eq!(tree[0]["entry"]["id"], u1);
        let kids = tree[0]["children"].as_array().unwrap();
        // a1 and b1 both hang off u1, timestamp-ordered (a1 first).
        assert_eq!(kids.len(), 2, "{kids:?}");
        assert_eq!(kids[0]["entry"]["id"], a1);
        assert_eq!(kids[1]["entry"]["id"], b1);

        let rows = tree_rows_marked(&tree, s.leaf_id().as_deref());
        // Pre-order DFS: root first, then its children depth-first.
        assert_eq!(rows[0].0, u1);
        // The marker sits after the depth indent ("  ● …").
        let leaf_row = rows.iter().find(|(id, _)| id == &b1).unwrap();
        assert!(
            leaf_row.1.trim_start().starts_with("●"),
            "leaf marked: {rows:?}"
        );
        assert!(
            rows.iter()
                .filter(|(id, _)| id != &b1)
                .all(|(_, t)| !t.contains("●")),
            "only the leaf is marked: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `entry_stats`: the upstream `getSessionStats` scan — message
    /// counts, tool calls from assistant content, tokens from assistant /
    /// toolResult / compaction / branch-summary usage, cost from the
    /// per-turn `usage` entries.
    #[test]
    fn entry_stats_counts_match_upstream_semantics() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path.clone(), "/w").unwrap();
        s.append_message(&user("q"));
        s.append_message(&json!({"role":"assistant",
            "content":[{"type":"toolCall","id":"t1","name":"bash","input":{}},
                         {"type":"text","text":"ok"}],
            "usage":{"input":10,"output":5,"cacheRead":1,"cacheWrite":2},
            "timestamp":"t"}));
        s.append_message(&json!({"role":"toolResult","toolCallId":"t1","content":"r",
            "usage":{"input":3,"output":0,"cacheRead":0,"cacheWrite":0},"timestamp":"t"}));
        s.append_message(&assistant("done"));
        s.set_usage(
            &crate::model::Usage {
                input: 20,
                output: 7,
                cache_read: 4,
                cache_write: 1,
            },
            0.25,
        );

        let e = entry_stats(&s.entries());
        assert_eq!(e.total_messages, 4);
        assert_eq!(e.user_messages, 1);
        assert_eq!(e.assistant_messages, 2);
        assert_eq!(e.tool_results, 1);
        assert_eq!(e.tool_calls, 1);
        // Tokens come from message + compaction/branch-summary usage only:
        // pi-rust's per-turn `usage` entry holds the SAME turn tokens
        // (its cost ledger), so counting them would double-count. Cost
        // comes from the usage entry's costUsd (the only cost store).
        assert_eq!(e.input, 13);
        assert_eq!(e.output, 5);
        assert_eq!(e.cache_read, 1);
        assert_eq!(e.cache_write, 2);
        assert!((e.cost - 0.25).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(&d);
    }
}

// E5S5 slice 3: the /import validator (upstream importFromJsonl's open
// step) — the hostile files in tests/fixtures/session-import must each
// fail with a TYPED, actionable error naming the file + the problem,
// never a panic and never a partial load.
#[cfg(test)]
mod wp4b_import_tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/session-import")
            .join(name)
    }

    /// A temp copy of a fixture — `Session::load` rewrites a migrated file
    /// in place, so tests must never load the repo's copy.
    fn fixture_copy(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-sess-mig-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        std::fs::copy(fixture(name), &p).unwrap();
        p
    }

    /// Every hostile file: a typed error naming the file + the problem.
    #[test]
    fn hostile_files_fail_typed_naming_file_and_problem() {
        // A truncated/broken JSON line.
        let p = fixture("corrupt-line.jsonl");
        let e = Session::load(&p).unwrap_err().to_string();
        assert!(e.contains(p.file_name().unwrap().to_str().unwrap()), "{e}");
        assert!(e.contains("not valid JSON"), "the JSON problem: {e}");
        assert!(e.contains("line 3"), "the line number: {e}");

        // A chain referencing a missing parent (a truncated file that
        // lost a middle entry).
        let p = fixture("truncated-chain.jsonl");
        let e = Session::load(&p).unwrap_err().to_string();
        assert!(e.contains("unknown parent"), "{e}");
        assert!(e.contains("missing999"), "the missing id: {e}");

        // A v2 header: migrated to v3 on load (no longer a hostile file).
        let p = fixture_copy("v2-header.jsonl");
        let s = Session::load(&p).unwrap();
        assert_eq!(s.id(), "oldversion001");
        drop(s);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());

        // No session header at all.
        let p = fixture("missing-header.jsonl");
        let e = Session::load(&p).unwrap_err().to_string();
        assert!(e.contains("not a session file"), "{e}");
    }

    /// v1/v2 files are auto-migrated to v3 on load (upstream
    /// `_loadEntries`): the file is rewritten in place (v3 header), v1
    /// entries get the 8-char id/parentId chain, a compaction's
    /// firstKeptEntryIndex becomes firstKeptEntryId, and the hookMessage
    /// role is renamed to custom. The fixtures are COPIED first — the
    /// migration rewrite must not touch the repo's copy.
    #[test]
    fn old_version_files_migrate_to_v3_on_load() {
        // v1: no version in the header, no id/parentId, a compaction with
        // firstKeptEntryIndex (the file position of the first kept entry).
        let p = fixture_copy("v1-linear.jsonl");
        let s = Session::load(&p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["version"], 3, "migrated on disk: {raw}");
        // The linear chain: 8-char ids, the first parented to null.
        assert_eq!(lines[1]["id"].as_str().unwrap().len(), 8, "{raw}");
        assert!(lines[1]["parentId"].is_null(), "{raw}");
        assert_eq!(lines[2]["parentId"], lines[1]["id"], "{raw}");
        // The compaction: the index (array position 2 = the assistant) is
        // mapped to that entry's id, the index itself is gone.
        let comp = &lines[3];
        assert_eq!(comp["firstKeptEntryId"], lines[2]["id"], "{raw}");
        assert!(comp.get("firstKeptEntryIndex").is_none(), "{raw}");
        // Resumable: the chain walked to the last entry, and the
        // compaction-aware transcript projects (summary, kept tail, after).
        assert_eq!(s.leaf_id().as_deref(), lines[4]["id"].as_str(), "{raw}");
        assert_eq!(s.transcript().len(), 3, "summary + kept + after");
        assert_eq!(s.transcript()[0]["role"], "compactionSummary");
        drop(s);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());

        // v2: the ids are kept, the hookMessage role is renamed, and a new
        // turn appends to the migrated (v3) file.
        let p = fixture_copy("v2-header.jsonl");
        let s = Session::load(&p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["version"], 3, "migrated on disk: {raw}");
        assert_eq!(lines[1]["id"], "c1", "v2 ids kept: {raw}");
        assert_eq!(lines[2]["message"]["role"], "custom", "{raw}");
        let id =
            s.append_message(&json!({"role":"user","content":[{"type":"text","text":"after"}]}));
        let raw2 = std::fs::read_to_string(&p).unwrap();
        let last: Value = serde_json::from_str(raw2.lines().last().unwrap()).unwrap();
        assert_eq!(last["id"], id, "{raw2}");
        assert_eq!(
            last["parentId"], "c2",
            "appended to the migrated chain: {raw2}"
        );
        drop(s);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());

        // An explicit "version":1 header migrates too (the v1 fixture
        // omits the field — the `?? 1` default).
        let d = std::env::temp_dir().join(format!(
            "pi-rust-sess-v1-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("v1.jsonl");
        std::fs::write(
            &p,
            "{\"type\":\"session\",\"version\":1,\"id\":\"v1x\",\"timestamp\":\"2026-12-07T00:00:00.000Z\",\"cwd\":\"/work\"}\n{\"type\":\"message\",\"timestamp\":\"2026-12-07T00:00:01.000Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}}\n",
        )
        .unwrap();
        Session::load(&p).unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(
            raw.lines().next().unwrap().contains("\"version\":3"),
            "explicit v1 header migrated: {raw}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An empty file: the typed empty error (a corrupt export).
    #[test]
    fn empty_file_fails_typed() {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-sess-empty-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("empty.jsonl");
        std::fs::write(&p, "").unwrap();
        let e = Session::load(&p).unwrap_err().to_string();
        assert!(e.contains("empty"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
