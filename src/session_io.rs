//! E5S5 slice 3: session I/O — `/export` (JSONL + HTML), the `/import`
//! file half, the `/share` artifacts, and the `/bug` report.
//!
//! Upstream semantic reference (pin 64a15f4):
//! - `core/session-export.ts` — `serializeSessionBranch` / `exportSessionToJsonl`
//!   (branch linearization, default `session-<ts>.jsonl` name).
//! - `core/export-html/index.ts` + `core/export-html/template.js` —
//!   `exportSessionToHtml`: a self-contained HTML transcript (messages,
//!   tool calls/results, thinking, model changes, compaction) + global
//!   stats (message/tool counts, tokens, cost).
//! - `modes/interactive/session-share.ts` — the share JSONL appends a
//!   trailing `pi.share` custom entry (system prompt + tool schemas).
//! - `core/bug-report.ts` — the report content shape (environment, model,
//!   session, diagnostics = failed assistant turns) and the
//!   `pi.bug-report` session record entry.
//!
//! Documented v0 gaps:
//! - The HTML is server-side rendered (the upstream template is a JS app
//!   that renders base64-embedded data) — same content and structure,
//!   not the same bytes.
//! - `/share` writes the artifacts to a temp dir and stops (no Radius
//!   gateway, no `gh gist` upload — the hosted part needs a service).
//! - `/bug` writes one paste-ready markdown file (no zip archive, no
//!   upload, no model-written summary); the transcript is always included
//!   (upstream asks interactively).

use crate::session::{entry_stats, extract_text, now_iso, Session};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Upstream `serializeSessionBranch`: the header (FRESH export timestamp,
/// the session's own id/cwd) followed by the ACTIVE branch root → leaf
/// with the `parentId` links rewritten into a linear chain (the first
/// entry gets `null`, each next entry is parented to its predecessor).
/// `trailing` appends export-only entries (the `/share` `pi.share` entry)
/// after the chain, parented to the leaf.
pub fn serialize_branch(session: &Session, trailing: Option<&Value>) -> String {
    let chain = session.chain();
    let mut out = String::new();
    out.push_str(&format!(
        "{}\n",
        json!({"type":"session","version":3,"id":session.id(),"timestamp":now_iso(),"cwd":session.cwd.lock().unwrap().clone()})
    ));
    let mut parent: Option<String> = None;
    for e in &chain {
        let mut e = e.clone();
        e["parentId"] = parent.clone().map(Value::from).unwrap_or(Value::Null);
        out.push_str(&format!("{e}\n"));
        parent = e.get("id").and_then(Value::as_str).map(str::to_string);
    }
    if let Some(t) = trailing {
        out.push_str(&format!("{t}\n"));
    }
    out
}

/// Upstream default export name: `session-<ISO timestamp, `:`/`.` →
/// `-`>.jsonl`.
pub fn default_jsonl_name() -> String {
    format!("session-{}.jsonl", now_iso().replace([':', '.'], "-"))
}

/// Upstream `exportSessionToJsonl` (the TUI `/export <path.jsonl>` half +
/// RPC `export_jsonl`): writes the serialized branch to `out`, or to the
/// default name in the process cwd. Parent dirs are created (upstream
/// `mkdirSync recursive`).
pub fn export_jsonl(session: &Session, out: Option<&Path>) -> Result<PathBuf> {
    let path = resolve_out(out, default_jsonl_name)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(&path, serialize_branch(session, None))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Upstream `exportToHtml` (the TUI `/export` default half + RPC
/// `export_html`): the self-contained HTML transcript. No `out` →
/// `pi-rust-session-<session file basename>.html` in the cwd (upstream
/// `pi-session-<basename>.html`). `extra` carries the upstream
/// `SessionData` presentation fields (`{systemPrompt?, tools?}`) —
/// rendered as collapsible blocks, omitted when absent.
pub fn export_html(
    session: &Session,
    out: Option<&Path>,
    extra: Option<&Value>,
) -> Result<PathBuf> {
    let path = match out {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => std::env::current_dir()
            .context("resolving export path")?
            .join(p),
        None => {
            let base = session
                .path()
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            std::env::current_dir()
                .context("resolving export path")?
                .join(format!("pi-rust-session-{base}.html"))
        }
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(&path, render_html(session, extra))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// An absolute/relative output path (relative → process cwd, upstream
/// `resolvePath`).
fn resolve_out(out: Option<&Path>, default: impl FnOnce() -> String) -> Result<PathBuf> {
    match out {
        Some(p) if p.is_absolute() => Ok(p.to_path_buf()),
        Some(p) => Ok(std::env::current_dir()
            .context("resolving export path")?
            .join(p)),
        None => Ok(std::env::current_dir()
            .context("resolving export path")?
            .join(default())),
    }
}

/// The HTML document (server-side rendered; see the module docs for the
/// v0 gap). The transcript is the ACTIVE branch root → leaf; the header
/// carries the identity + the upstream global stats (counts over ALL
/// entries — stats are session-wide, not branch-wide — tokens from
/// message/compaction usage, cost from the `usage` entries).
pub fn render_html(session: &Session, extra: Option<&Value>) -> String {
    let chain = session.chain();
    let stats = entry_stats(&session.entries());
    let total = stats.input + stats.output + stats.cache_read + stats.cache_write;
    let h = session.header().unwrap_or(Value::Null);
    let id8: String = session.id().chars().take(8).collect();
    let mut out = String::new();
    out.push_str("<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str(&format!("<title>pi-rust session {}</title>\n", esc(&id8)));
    out.push_str("<style>\n");
    out.push_str(
        "body{background:#1a1a20;color:#e6e6e6;font:14px/1.5 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;margin:0;padding:24px;}\n",
    );
    out.push_str("h1{font-size:18px;margin:0 0 8px;}\n");
    out.push_str(".meta{display:flex;flex-wrap:wrap;gap:4px 24px;margin:0 0 16px;}\n");
    out.push_str(".info-item{color:#9a9aa5;}\n.info-value{color:#e6e6e6;}\n");
    out.push_str("details{margin:0 0 8px;}\nsummary{cursor:pointer;color:#7aa2f7;}\n");
    out.push_str(
        "pre{white-space:pre-wrap;word-wrap:break-word;background:#24242c;padding:8px;border-radius:4px;}\n",
    );
    out.push_str(
        ".message{margin:0 0 12px;padding:8px 12px;border-radius:4px;border-left:3px solid #33333d;}\n",
    );
    out.push_str(".user{border-left-color:#7aa2f7;background:#24242c;}\n");
    out.push_str(".assistant{border-left-color:#9ece6a;background:#24242c;}\n");
    out.push_str(".tool-result{border-left-color:#e0af68;background:#24242c;}\n");
    out.push_str(".tool-result.error,.error{color:#f47067;}\n");
    out.push_str(
        ".role{font-weight:bold;color:#9a9aa5;font-size:12px;text-transform:uppercase;}\n",
    );
    out.push_str(".ts{color:#9a9aa5;font-size:11px;margin-top:4px;}\n");
    out.push_str(".thinking{color:#9a9aa5;font-style:italic;}\n");
    out.push_str(
        ".tool-call{margin:4px 0;padding:6px 8px;background:#2a2a33;border-radius:4px;}\n",
    );
    out.push_str(".tool-name{color:#7aa2f7;font-weight:bold;}\n");
    out.push_str(".dim{color:#9a9aa5;font-size:12px;}\n");
    out.push_str(".compaction{border-left-color:#f47067;}\n");
    out.push_str("</style>\n</head>\n<body>\n");
    // Header: identity + the upstream global stats block.
    out.push_str("<header>\n<h1>pi-rust session</h1>\n<div class=\"meta\">\n");
    out.push_str(&format!(
        "<div class=\"info-item\">ID: <span class=\"info-value\">{}</span></div>\n",
        esc(&session.id())
    ));
    out.push_str(&format!(
        "<div class=\"info-item\">File: <span class=\"info-value\">{}</span></div>\n",
        esc(&session.path().to_string_lossy())
    ));
    if let Some(cwd) = h
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
    {
        out.push_str(&format!(
            "<div class=\"info-item\">CWD: <span class=\"info-value\">{}</span></div>\n",
            esc(cwd)
        ));
    }
    if let Some(ts) = h.get("timestamp").and_then(Value::as_str) {
        out.push_str(&format!(
            "<div class=\"info-item\">Created: <span class=\"info-value\">{}</span></div>\n",
            esc(ts)
        ));
    }
    if let Some(name) = session.name().filter(|n| !n.is_empty()) {
        out.push_str(&format!(
            "<div class=\"info-item\">Name: <span class=\"info-value\">{}</span></div>\n",
            esc(&name)
        ));
    }
    out.push_str(&format!(
        "<div class=\"info-item\">Messages: <span class=\"info-value\">{u} user, {a} assistant</span></div>\n",
        u = stats.user_messages,
        a = stats.assistant_messages
    ));
    out.push_str(&format!(
        "<div class=\"info-item\">Tools: <span class=\"info-value\">{c} calls, {r} results</span></div>\n",
        c = stats.tool_calls,
        r = stats.tool_results
    ));
    out.push_str(&format!(
        "<div class=\"info-item\">Tokens: <span class=\"info-value\">{t} ({i} in, {o} out, {cr} cache read, {cw} cache write)</span></div>\n",
        t = total,
        i = stats.input,
        o = stats.output,
        cr = stats.cache_read,
        cw = stats.cache_write
    ));
    out.push_str(&format!(
        "<div class=\"info-item\">Cost: <span class=\"info-value\">${c:.3}</span></div>\n",
        c = stats.cost
    ));
    out.push_str("</div>\n");
    // The upstream `SessionData.systemPrompt` / `SessionData.tools`
    // presentation fields (collapsible, only when the caller has them).
    if let Some(x) = extra {
        if let Some(sp) = x.get("systemPrompt").and_then(Value::as_str) {
            out.push_str("<details><summary>System Prompt</summary>\n");
            out.push_str(&format!("<pre>{}</pre>\n</details>\n", esc(sp)));
        }
        if let Some(tools) = x.get("tools").and_then(Value::as_array) {
            if !tools.is_empty() {
                out.push_str("<details><summary>Tools</summary>\n<ul>\n");
                for t in tools {
                    out.push_str(&format!(
                        "<li><code>{}</code> — {}</li>\n",
                        esc(t.get("name").and_then(Value::as_str).unwrap_or_default()),
                        esc(t
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default())
                    ));
                }
                out.push_str("</ul>\n</details>\n");
            }
        }
    }
    out.push_str("</header>\n<main>\n");
    for e in &chain {
        out.push_str(&render_entry(e));
    }
    out.push_str("</main>\n</body>\n</html>\n");
    out
}

/// One entry of the active branch (the upstream `renderEntry` semantics,
/// server-side): user/assistant/tool-result cards, tool calls with args,
/// thinking blocks, model/thinking changes, compaction/branch summaries,
/// custom messages, dim one-liners for the bookkeeping entries.
fn render_entry(e: &Value) -> String {
    match e.get("type").and_then(Value::as_str) {
        Some("message") => render_message(e),
        Some("custom_message") => {
            let content = extract_text(e);
            let hidden = e.get("display").and_then(Value::as_bool) == Some(false);
            let mut out = String::new();
            out.push_str(&format!(
                "<div class=\"message{}\">\n<div class=\"role\">[{}] custom</div>\n",
                if hidden { " dim" } else { "" },
                esc(e.get("customType").and_then(Value::as_str).unwrap_or_default())
            ));
            if !content.is_empty() {
                out.push_str(&format!("<div class=\"text\">{}</div>\n", esc(&content)));
            }
            out.push_str(&ts_line(e));
            out.push_str("</div>\n");
            out
        }
        Some("model_change") => format!(
            "<div class=\"message dim\">\n<div class=\"role\">model change</div>\n<div class=\"text\">Switched to model: {}/{}</div>\n{}\n</div>\n",
            esc(e.get("provider").and_then(Value::as_str).unwrap_or_default()),
            esc(e.get("modelId").and_then(Value::as_str).unwrap_or_default()),
            ts_line(e)
        ),
        Some("thinking_level_change") => format!(
            "<div class=\"message dim\">\n<div class=\"role\">thinking level</div>\n<div class=\"text\">{}</div>\n{}\n</div>\n",
            esc(e.get("thinkingLevel").and_then(Value::as_str).unwrap_or_default()),
            ts_line(e)
        ),
        Some("compaction") => format!(
            "<div class=\"message compaction\">\n<div class=\"role\">compaction</div>\n<div class=\"text\">Compacted from {} tokens</div>\n<div class=\"text\">{}</div>\n{}\n</div>\n",
            e.get("tokensBefore").and_then(Value::as_u64).unwrap_or(0),
            esc(e.get("summary").and_then(Value::as_str).unwrap_or_default()),
            ts_line(e)
        ),
        Some("branch_summary") => format!(
            "<div class=\"message dim\">\n<div class=\"role\">branch summary</div>\n<div class=\"text\">{}</div>\n{}\n</div>\n",
            esc(e.get("summary").and_then(Value::as_str).unwrap_or_default()),
            ts_line(e)
        ),
        Some("usage") => format!(
            "<div class=\"message dim\">\n<div class=\"role\">usage {}</div>\n<div class=\"text\">{}</div>\n{}\n</div>\n",
            esc(e.get("kind").and_then(Value::as_str).unwrap_or_default()),
            esc(&e.to_string()),
            ts_line(e)
        ),
        Some("custom") => format!(
            "<div class=\"message dim\">\n<div class=\"role\">[{}] custom</div>\n{}\n</div>\n",
            esc(e.get("customType").and_then(Value::as_str).unwrap_or_default()),
            ts_line(e)
        ),
        Some("label") => format!(
            "<div class=\"message dim\">\n<div class=\"role\">label</div>\n<div class=\"text\">{}</div>\n{}\n</div>\n",
            esc(e.get("label").and_then(Value::as_str).unwrap_or_default()),
            ts_line(e)
        ),
        Some("session_info") => format!(
            "<div class=\"message dim\">\n<div class=\"role\">session info</div>\n<div class=\"text\">name: {}</div>\n{}\n</div>\n",
            esc(e.get("name").and_then(Value::as_str).unwrap_or_default()),
            ts_line(e)
        ),
        _ => String::new(),
    }
}

fn render_message(e: &Value) -> String {
    let m = e.get("message").cloned().unwrap_or(Value::Null);
    let role = m.get("role").and_then(Value::as_str).unwrap_or_default();
    let mut out = String::new();
    match role {
        "user" => {
            out.push_str("<div class=\"message user\">\n");
            out.push_str("<div class=\"role\">user</div>\n");
            let text = extract_text(&m);
            if !text.is_empty() {
                out.push_str(&format!("<div class=\"text\">{}</div>\n", esc(&text)));
            }
            out.push_str(&ts_line(e));
            out.push_str("</div>\n");
        }
        "assistant" => {
            out.push_str("<div class=\"message assistant\">\n");
            out.push_str("<div class=\"role\">assistant</div>\n");
            let blocks = m
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            // Pass 1: thinking + text blocks (upstream order).
            for b in &blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("thinking") => {
                        if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                            if !t.trim().is_empty() {
                                out.push_str(&format!(
                                    "<div class=\"thinking\">{}</div>\n",
                                    esc(t)
                                ));
                            }
                        }
                    }
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            if !t.trim().is_empty() {
                                out.push_str(&format!("<div class=\"text\">{}</div>\n", esc(t)));
                            }
                        }
                    }
                    _ => {}
                }
            }
            // Pass 2: tool calls (upstream renders them after the text).
            for b in &blocks {
                if b.get("type").and_then(Value::as_str) != Some("toolCall") {
                    continue;
                }
                let args = match b.get("input").or_else(|| b.get("arguments")) {
                    Some(a) if !a.is_null() => a.to_string(),
                    _ => "{}".to_string(),
                };
                out.push_str("<div class=\"tool-call\">\n");
                out.push_str(&format!(
                    "<span class=\"tool-name\">{}</span>\n<pre>{}</pre>\n",
                    esc(b.get("name").and_then(Value::as_str).unwrap_or_default()),
                    esc(&args)
                ));
                out.push_str("</div>\n");
            }
            if m.get("provider").is_some() || m.get("model").is_some() {
                let pm = [
                    m.get("provider")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    m.get("model").and_then(Value::as_str).unwrap_or_default(),
                ]
                .join("/");
                out.push_str(&format!("<div class=\"ts\">{}</div>\n", esc(&pm)));
            }
            match m.get("stopReason").and_then(Value::as_str) {
                Some("error") => out.push_str(&format!(
                    "<div class=\"error\">Error: {}</div>\n",
                    esc(m
                        .get("errorMessage")
                        .and_then(Value::as_str)
                        .unwrap_or("Unknown error"))
                )),
                Some("aborted") => out.push_str("<div class=\"error\">Aborted</div>\n"),
                _ => {}
            }
            out.push_str(&ts_line(e));
            out.push_str("</div>\n");
        }
        "toolResult" => {
            let is_error = m.get("isError").and_then(Value::as_bool) == Some(true);
            out.push_str(&format!(
                "<div class=\"message tool-result{}\">\n",
                if is_error { " error" } else { "" }
            ));
            out.push_str(&format!(
                "<div class=\"role\">tool result — {}</div>\n",
                esc(m
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or_default())
            ));
            let text = extract_text(&m);
            if !text.is_empty() {
                out.push_str(&format!("<div class=\"text\">{}</div>\n", esc(&text)));
            }
            out.push_str(&ts_line(e));
            out.push_str("</div>\n");
        }
        _ => {
            // system / custom roles: a dim one-liner (v0 sessions rarely
            // carry them; the content is not dropped silently).
            out.push_str("<div class=\"message dim\">\n");
            out.push_str(&format!("<div class=\"role\">{}</div>\n", esc(role)));
            let text = extract_text(&m);
            if !text.is_empty() {
                out.push_str(&format!("<div class=\"text\">{}</div>\n", esc(&text)));
            }
            out.push_str(&ts_line(e));
            out.push_str("</div>\n");
        }
    }
    out
}

/// The entry timestamp line (upstream `formatTimestamp` equivalent, v0:
/// the raw ISO string).
fn ts_line(e: &Value) -> String {
    match e.get("timestamp").and_then(Value::as_str) {
        Some(ts) => format!("<div class=\"ts\">{}</div>\n", esc(ts)),
        None => String::new(),
    }
}

/// Minimal HTML escaping. The transcript is trusted local data, but
/// session metadata (header id, entry timestamps, provider/model) can
/// come from a third-party file (via `/import` or `--resume`) and must
/// not break the document (XSS in the exported/shared HTML).
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The `/share` JSONL: the branch plus the upstream trailing `pi.share`
/// custom entry (system prompt + tool schemas for the session viewer),
/// parented to the branch leaf.
pub fn share_jsonl(session: &Session, system_prompt: String, tools: Vec<Value>) -> String {
    let chain = session.chain();
    let leaf = chain
        .last()
        .and_then(|e| e.get("id").and_then(Value::as_str))
        .map(str::to_string);
    let trailing = json!({
        "type": "custom",
        "customType": "pi.share",
        "id": uuid::Uuid::new_v4().simple().to_string().chars().take(8).collect::<String>(),
        "parentId": leaf,
        "timestamp": now_iso(),
        "data": {"systemPrompt": system_prompt, "tools": tools},
    });
    serialize_branch(session, Some(&trailing))
}

#[cfg(test)]
mod wp4b_tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-sio-{}-{}",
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
            "model":"fake","usage":{"input":10,"output":5,"cacheRead":1,"cacheWrite":2},
            "stopReason":"stop","timestamp":"2025-01-01T00:00:01.000Z"})
    }

    /// A session with one abandoned branch: u1 → a1, then the leaf is
    /// moved back to u1 and a2 appended (the active path is u1 → a2).
    fn branched(d: &Path) -> (Session, String, String, String) {
        let path = d.join("s.jsonl");
        let s = Session::create(path, "/work/demo").unwrap();
        let u1 = s.append_message(&user("q"));
        s.append_message(&assistant("A1"));
        s.branch_to(&u1).unwrap();
        let a2 = s.append_message(&assistant("A2"));
        (s, u1.clone(), a2.clone(), u1)
    }

    /// `serialize_branch`: the upstream linearization — header (fresh
    /// timestamp, same id/cwd), the ACTIVE path only, parentId rewritten
    /// into a chain (first null). The abandoned branch stays out.
    #[test]
    fn serialize_branch_linearizes_the_active_path() {
        let d = tmpdir();
        let (s, u1, a2, _) = branched(&d);
        let raw = serialize_branch(&s, None);
        let lines: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3, "header + 2 chain entries: {raw}");
        assert_eq!(lines[0]["type"], "session");
        assert_eq!(lines[0]["id"], s.id());
        assert_eq!(lines[0]["cwd"], "/work/demo");
        assert_ne!(
            lines[0]["timestamp"].as_str().unwrap(),
            "2025-01-01T00:00:00.000Z",
            "the export header gets a fresh timestamp"
        );
        assert_eq!(lines[1]["id"], u1);
        assert!(lines[1]["parentId"].is_null(), "first entry is root: {raw}");
        assert_eq!(lines[2]["id"], a2);
        assert_eq!(lines[2]["parentId"], u1, "re-linearized chain: {raw}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The /export → /import round-trip: the exported file re-loads as a
    /// session with the same id + transcript + leaf (the e2e pins it over
    /// RPC).
    #[test]
    fn export_jsonl_roundtrip_reloads_identical() {
        let d = tmpdir();
        let (s, _u1, a2, _root) = branched(&d);
        let out = d.join("exp.jsonl");
        let p = export_jsonl(&s, Some(std::path::Path::new(&out))).unwrap();
        assert_eq!(p, out);
        let raw = std::fs::read_to_string(&out).unwrap();
        assert_eq!(raw.lines().count(), 3);
        let loaded = Session::load(&out).unwrap();
        assert_eq!(loaded.id(), s.id());
        assert_eq!(loaded.transcript(), s.transcript(), "same transcript");
        assert_eq!(loaded.leaf_id().as_deref(), Some(a2.as_str()), "same leaf");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The default name (upstream `session-<ISO, :/. → ->.jsonl`): the
    /// timestamp keeps alphanumerics + `-`/`T`, the separators become `-`.
    #[test]
    fn default_jsonl_name_shape() {
        let n = default_jsonl_name();
        assert!(n.starts_with("session-") && n.ends_with(".jsonl"), "{n}");
        let body = n.trim_start_matches("session-").trim_end_matches(".jsonl");
        assert!(
            !body.contains(':') && !body.contains('.'),
            "separators stripped: {n}"
        );
        assert!(
            body.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == 'T'),
            "{n}"
        );
    }

    /// The HTML: transcript content (user/assistant/tool call/result,
    /// escaped), the structure, and the stats block (tokens + the usage
    /// entry's cost) on a synthetic session.
    #[test]
    fn render_html_transcript_structure_and_stats() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path, "/work/demo").unwrap();
        s.append_message(&user("hello <html> & \"world\""));
        s.append_message(&json!({"role":"assistant",
            "content":[{"type":"thinking","thinking":"hmm <x>"},
                         {"type":"text","text":"use bash"},
                         {"type":"toolCall","id":"t1","name":"bash","input":{"command":"ls -la"}}],
            "api":"fake","provider":"fake","model":"fake",
            "usage":{"input":10,"output":5,"cacheRead":1,"cacheWrite":2},
            "stopReason":"stop","timestamp":"2025-01-01T00:00:02.000Z"}));
        s.append_message(&json!({"role":"toolResult","toolCallId":"t1","toolName":"bash",
            "content":[{"type":"text","text":"<dir>"}],"isError":false,"timestamp":"2025-01-01T00:00:03.000Z"}));
        s.set_usage(
            &crate::model::Usage {
                input: 10,
                output: 5,
                cache_read: 1,
                cache_write: 2,
            },
            0.25,
        );
        let extra = Some(
            &json!({"systemPrompt":"You are pi.","tools":[{"name":"bash","description":"run a command"}]}),
        );
        let html = render_html(&s, extra);

        // Structure.
        for needle in [
            "<!DOCTYPE html>",
            "<title>pi-rust session",
            "class=\"message user\"",
            "class=\"message assistant\"",
            "class=\"message tool-result\"",
            "class=\"tool-call\"",
            "class=\"thinking\"",
            "<details><summary>System Prompt</summary>",
            "<details><summary>Tools</summary>",
        ] {
            assert!(html.contains(needle), "missing {needle}:\n{html}");
        }
        // Content: escaped, never raw.
        assert!(
            html.contains("hello &lt;html&gt; &amp; &quot;world&quot;"),
            "user text escaped:\n{html}"
        );
        assert!(html.contains("hmm &lt;x&gt;"), "thinking escaped:\n{html}");
        assert!(html.contains("use bash"), "assistant text:\n{html}");
        assert!(html.contains("bash"), "tool name:\n{html}");
        assert!(html.contains("ls -la"), "tool args:\n{html}");
        assert!(html.contains("&lt;dir&gt;"), "tool result escaped:\n{html}");
        assert!(
            !html.contains("hello <html>"),
            "raw HTML must stay escaped:\n{html}"
        );
        // The /export presentation extras (upstream SessionData).
        assert!(html.contains("You are pi."), "system prompt:\n{html}");
        assert!(html.contains("run a command"), "tool description:\n{html}");
        // Stats: the assistant usage tokens + the usage entry's cost.
        assert!(
            html.contains("18 (10 in, 5 out, 1 cache read, 2 cache write)"),
            "tokens:\n{html}"
        );
        assert!(html.contains("$0.250"), "cost:\n{html}");
        assert!(html.contains("1 user, 1 assistant"), "counts:\n{html}");
        assert!(html.contains("1 calls, 1 results"), "tool counts:\n{html}");
        // Identity.
        assert!(html.contains(&s.id()), "session id:\n{html}");
        assert!(html.contains("/work/demo"), "cwd:\n{html}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `export_html` without `extra` (the RPC path with no state): the
    /// presentation blocks are simply absent, everything else renders.
    #[test]
    fn render_html_without_extras() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path, "/w").unwrap();
        s.append_message(&user("hi"));
        let html = render_html(&s, None);
        assert!(!html.contains("System Prompt</summary>"), "{html}");
        assert!(!html.contains("Tools</summary>"), "{html}");
        assert!(html.contains("hi"), "{html}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Bug round 1: hostile session METADATA — the header id (title),
    /// entry timestamps, and an assistant provider/model field — with
    /// HTML payloads (realistic via `/import` or `--resume` of a file
    /// from a third party). The exported HTML must contain NO raw tags,
    /// only the escaped forms (the transcript body was already escaped;
    /// these three metadata interpolations were not).
    #[test]
    fn render_html_escapes_hostile_session_metadata() {
        let d = tmpdir();
        let path = d.join("hostile.jsonl");
        let header = json!({"type":"session","version":3,
            "id":"x</title><script>alert(1)</script>rest",
            "timestamp":"2025-01-01T00:00:00.000Z","cwd":"/w"});
        let e1 = json!({"type":"message","id":"e1","parentId":null,
            "timestamp":"2026-01-01T00:00:00.000Z</div><script>alert(10)</script>",
            "message":{"role":"user","content":[{"type":"text","text":"hi"}]}});
        let e2 = json!({"type":"message","id":"e2","parentId":"e1",
            "timestamp":"2026-01-01T00:00:01.000Z</div><script>alert(10)</script>",
            "message":{"role":"assistant","content":[{"type":"text","text":"ok"}],
                "api":"fake","provider":"fake</div><script>alert(11)</script>",
                "model":"fake-model","stopReason":"stop"}});
        std::fs::write(&path, format!("{header}\n{e1}\n{e2}\n")).unwrap();
        let s = Session::load(&path).unwrap();
        let html = render_html(&s, None);

        // No raw tags anywhere (the payloads must be inert).
        assert!(
            !html.contains("<script>"),
            "raw <script> in the HTML:\n{html}"
        );
        // The escaped forms are present: title (header id, first 8 chars
        // — `x</title` → `x&lt;/title`, the reviewer's title-mangle shape,
        // now inert), entry timestamps, provider/model line.
        assert!(
            html.contains("<title>pi-rust session x&lt;/title</title>"),
            "escaped header id in the title:\n{html}"
        );
        assert!(
            html.contains(
                "2026-01-01T00:00:00.000Z&lt;/div&gt;&lt;script&gt;alert(10)&lt;/script&gt;"
            ),
            "escaped entry timestamp:\n{html}"
        );
        assert!(
            html.contains("fake&lt;/div&gt;&lt;script&gt;alert(11)&lt;/script&gt;/fake-model"),
            "escaped provider/model line:\n{html}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The /share JSONL: the branch + the trailing `pi.share` custom
    /// entry, parented to the leaf, carrying prompt + tools (upstream
    /// createShareTrailingEntries shape).
    #[test]
    fn share_jsonl_appends_the_pi_share_entry() {
        let d = tmpdir();
        let (s, _u1, a2, _) = branched(&d);
        let raw = share_jsonl(
            &s,
            "You are pi.".into(),
            vec![json!({"name":"bash","description":"run","parameters":{}})],
        );
        let lines: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 4, "header + 2 chain + trailing: {raw}");
        let last = &lines[3];
        assert_eq!(last["type"], "custom");
        assert_eq!(last["customType"], "pi.share");
        assert_eq!(last["parentId"], a2, "parented to the leaf: {raw}");
        assert_eq!(last["data"]["systemPrompt"], "You are pi.");
        assert_eq!(last["data"]["tools"][0]["name"], "bash");
        let id = last["id"].as_str().unwrap().to_string();
        assert_eq!(id.len(), 8, "upstream 8-char id: {raw}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An empty session exports (header only / one message card less) —
    /// the upstream `Nothing to export yet` guard is about the FILE, which
    /// pi-rust always has (the header is written at create).
    #[test]
    fn empty_session_exports() {
        let d = tmpdir();
        let path = d.join("s.jsonl");
        let s = Session::create(path, "/w").unwrap();
        let raw = serialize_branch(&s, None);
        assert_eq!(raw.lines().count(), 1, "header only: {raw}");
        let out = d.join("e.jsonl");
        export_jsonl(&s, Some(std::path::Path::new(&out))).unwrap();
        let html = render_html(&s, None);
        assert!(html.contains("<main>\n</main>"), "{html}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
