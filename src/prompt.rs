//! E5S1: the out-of-the-box system prompt + project context-file discovery —
//! the port of upstream `system-prompt.ts` (`buildSystemPromptSections`) and
//! `resource-loader.ts` (`loadProjectContextFiles`, the SYSTEM.md /
//! APPEND_SYSTEM.md discovery) against the pinned commit.
//!
//! Section order (upstream): the untagged `preamble` first, then the wrapped
//! sections in this order: `tools`, `rules`, `addendum` (APPEND_SYSTEM.md),
//! `project_context` (the discovered context files), `skills`, `cwd`.
//! E5S9: the `mcp_servers` section (the core MCP host's contribution,
//! upstream `renderServersSection`) lands last — upstream the mcp extension
//! adds it to the section map in `before_agent_start`, after the base
//! sections incl. `cwd`. Extension-patched sections (the
//! `before_agent_start` `sections` decision, `agent.rs`' `apply_prompt_sections`)
//! still append after this base — the custom-section rendering is unchanged.
//!
//! Documented v0 divergences from upstream: no `docs` section (the release
//! ships no docs tree to point at), no git-worktree context-file shadowing
//! (the nested-worktree edge case in `findShadowedContextFile`), and no
//! character caps in the `mcp_servers` section (upstream shrinks descriptions
//! to fit 4096 chars — `mcp::McpHost::servers_section`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The default preamble (upstream `buildSystemPromptSections`, verbatim).
/// A discovered SYSTEM.md REPLACES it (and the `tools`/`rules` sections it
/// heads — upstream `customPrompt` semantics).
const PREAMBLE: &str = "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code.";

/// The per-directory context-file candidates (upstream
/// `loadContextFileFromDir` order — the first existing regular file wins).
const CONTEXT_FILE_CANDIDATES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

/// The built-in tools' prompt contributions (upstream
/// `*ToolSystemPromptContribution`, verbatim). A tool only appears in the
/// `tools` section when it has a contribution (upstream
/// `visibleTools = declaredTools.filter(!!toolSnippets[name])`).
const TOOL_CONTRIBUTIONS: [(&str, &str, &[&str]); 8] = [
    (
        "read",
        "Read file contents",
        &["Use read to examine files instead of cat or sed."],
    ),
    (
        "bash",
        "Execute bash commands (ls, grep, find, etc.)",
        &["You can inspect PI_* environment variables for current model and session details."],
    ),
    (
        "edit",
        "Make precise file edits with exact text replacement, including multiple disjoint edits in one call",
        &[
            "Use edit for targeted changes. Batch changes to one file in a single call.",
            "Each edits[].oldText must exactly and uniquely match the original file. Keep matches short and non-overlapping; merge nearby changes without including large unchanged regions.",
        ],
    ),
    ("write", "Create or overwrite files", &["Use write only for new files or complete rewrites."]),
    ("grep", "Search file contents for patterns (respects .gitignore)", &[]),
    ("find", "Find files by glob pattern (respects .gitignore)", &[]),
    ("ls", "List directory contents", &[]),
    (
        "powershell",
        "Execute PowerShell commands",
        &["You can inspect PI_* environment variables for current model and session details."],
    ),
];

fn contribution(name: &str) -> Option<(&str, &[&str])> {
    TOOL_CONTRIBUTIONS
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, s, g)| (*s, *g))
}

/// Read a file with the BOM stripped (upstream `stripBom`); a read failure
/// is a one-line diagnostic and the file is skipped (upstream warns the
/// same way).
fn read_text(p: &Path) -> Option<String> {
    match std::fs::read_to_string(p) {
        Ok(s) => Some(s.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(s)),
        Err(e) => {
            crate::corelog::line(&format!(
                "[core] could not read context file {}: {e}",
                p.display()
            ));
            None
        }
    }
}

/// The first existing context-file candidate in `dir` (upstream
/// `loadContextFileFromDir`).
fn context_file_in_dir(dir: &Path) -> Option<(PathBuf, String)> {
    for name in CONTEXT_FILE_CANDIDATES {
        let p = dir.join(name);
        if p.is_file() {
            if let Some(content) = read_text(&p) {
                return Some((p, content));
            }
        }
    }
    None
}

/// The project context files (upstream `loadProjectContextFiles`): the
/// agent-dir (global) file first, then the ancestor walk from `cwd` upward
/// (nearest ancestor first), deduped by canonical path.
pub fn discover_context_files(cwd: &Path, agent_dir: &Path) -> Vec<(PathBuf, String)> {
    let mut files: Vec<(PathBuf, String)> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let push =
        |files: &mut Vec<(PathBuf, String)>, seen: &mut HashSet<PathBuf>, f: (PathBuf, String)| {
            // Dedupe on the canonical path (macOS /tmp -> /private/tmp; a
            // worktree file symlinking the ancestor's copy).
            let key = f.0.canonicalize().unwrap_or_else(|_| f.0.clone());
            if seen.insert(key) {
                files.push(f);
            }
        };
    if let Some(f) = context_file_in_dir(agent_dir) {
        push(&mut files, &mut seen, f);
    }
    let mut ancestors: Vec<(PathBuf, String)> = Vec::new();
    let mut current = cwd.to_path_buf();
    loop {
        if let Some(f) = context_file_in_dir(&current) {
            ancestors.insert(0, f);
        }
        match current.parent() {
            Some(p) if p != current => current = p.to_path_buf(),
            _ => break,
        }
    }
    for f in ancestors {
        push(&mut files, &mut seen, f);
    }
    files
}

/// `SYSTEM.md` (replaces the default prompt): the project's
/// `<cwd>/.pi/SYSTEM.md` when the project is trusted, else the global
/// `<agentDir>/SYSTEM.md` (upstream `discoverSystemPromptFile`).
pub fn discover_system_prompt(
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Option<(PathBuf, String)> {
    let project = cwd.join(".pi").join("SYSTEM.md");
    if project_trusted && project.is_file() {
        return read_text(&project).map(|c| (project, c));
    }
    let global = agent_dir.join("SYSTEM.md");
    if global.is_file() {
        return read_text(&global).map(|c| (global, c));
    }
    None
}

/// `APPEND_SYSTEM.md` (appended as the `addendum` section): the project's
/// `<cwd>/.pi/APPEND_SYSTEM.md` when trusted, else the global
/// `<agentDir>/APPEND_SYSTEM.md` (upstream `discoverAppendSystemPromptFile`).
pub fn discover_append_system_prompt(
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Option<String> {
    let project = cwd.join(".pi").join("APPEND_SYSTEM.md");
    if project_trusted && project.is_file() {
        return read_text(&project);
    }
    let global = agent_dir.join("APPEND_SYSTEM.md");
    if global.is_file() {
        return read_text(&global);
    }
    None
}

/// E5S12 slice B (upstream `resolvePromptInput`, resource-loader.ts): the
/// CLI prompt value (`--system-prompt`/`--append-system-prompt`) is an
/// existing file path -> its contents (BOM stripped; a read failure is a
/// warning and the literal value is used), else the literal text. Relative
/// paths resolve from the process cwd (upstream `existsSync(input)`).
pub fn resolve_prompt_input(raw: &str) -> String {
    let p = Path::new(raw);
    if p.is_file() {
        match std::fs::read_to_string(p) {
            Ok(s) => return s.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(s),
            Err(e) => {
                crate::corelog::line(&format!(
                    "[core] Warning: Could not read system prompt file {raw}: {e}"
                ));
                return raw.to_string();
            }
        }
    }
    raw.to_string()
}

/// The `<rules>` section (upstream `buildRules`, verbatim logic).
fn build_rules(selected_tools: &[String]) -> String {
    let mut rules: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let add = |rules: &mut Vec<String>, seen: &mut HashSet<String>, rule: &str| {
        let n = rule.trim().to_string();
        if n.is_empty() || seen.contains(&n) {
            return;
        }
        // The push consumes `n`; the set keeps a clone (rules are few).
        seen.insert(n.clone());
        rules.push(n);
    };
    // The selection predicates (upstream reads the same selectedTools).
    let sel = |t: &str| selected_tools.iter().any(|s| s == t);
    let has_bash = sel("bash");
    let has_powershell = sel("powershell");
    if (has_bash || has_powershell) && !sel("grep") && !sel("find") && !sel("ls") {
        if has_bash && has_powershell {
            add(
                &mut rules,
                &mut seen,
                "Use bash or PowerShell for file operations like listing, searching, and finding files",
            );
        } else if has_powershell {
            add(
                &mut rules,
                &mut seen,
                "Use PowerShell for file operations like listing, searching, and finding files",
            );
        } else {
            add(
                &mut rules,
                &mut seen,
                "Use bash for file operations like ls, rg, find",
            );
        }
    }
    for name in selected_tools {
        if let Some((_, guidelines)) = contribution(name) {
            for g in guidelines {
                add(&mut rules, &mut seen, g);
            }
        }
    }
    add(&mut rules, &mut seen, "Be concise in your responses");
    add(
        &mut rules,
        &mut seen,
        "Show file paths clearly when working with files",
    );
    rules
        .iter()
        .map(|r| format!("- {r}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `<tools>` section (upstream: only contributed tools are listed).
fn build_tools(selected_tools: &[String]) -> String {
    let visible: Vec<String> = selected_tools
        .iter()
        .filter_map(|t| contribution(t).map(|(s, _)| format!("- {t}: {s}")))
        .collect();
    let list = if visible.is_empty() {
        "(none)".to_string()
    } else {
        visible.join("\n")
    };
    format!("{list}\n\nAdditional tools may be available.")
}

/// The `<project_context>` section (upstream `renderProjectContext`).
fn render_project_context(files: &[(PathBuf, String)]) -> String {
    let mut parts = vec!["Project-specific instructions and guidelines:".to_string()];
    for (path, content) in files {
        parts.push(format!(
            "<project_instructions path=\"{}\">\n{content}\n</project_instructions>",
            path.display()
        ));
    }
    parts.join("\n\n")
}

/// The prompt input (what `agent.rs` assembles per run).
pub struct PromptInput<'a> {
    /// A discovered SYSTEM.md (replaces the preamble + `tools`/`rules`).
    pub custom_preamble: Option<&'a str>,
    /// A discovered APPEND_SYSTEM.md (the `addendum` section).
    pub append: Option<&'a str>,
    /// The currently active tool names (core order).
    pub selected_tools: Vec<String>,
    /// The pre-rendered skills block (`skills::format_for_prompt`, already
    /// golden-pinned to upstream); empty = no skills section.
    pub skills: String,
    /// The discovered context files (global first, then ancestors).
    pub context_files: Vec<(PathBuf, String)>,
    /// E5S9: the rendered `mcp_servers` section (`mcp::McpHost::servers_section`);
    /// None/empty = no MCP server with indirect tools (no section).
    pub mcp_servers: Option<String>,
    /// The working directory (upstream prints it with forward slashes).
    pub cwd: &'a str,
}

/// The ordered section map: (name, raw content) — `preamble` included
/// (unwrapped, upstream `SystemMessage.sections` shape).
pub fn section_map(input: &PromptInput) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    if let Some(custom) = input.custom_preamble {
        out.push(("preamble".into(), custom.to_string()));
    } else {
        out.push(("preamble".into(), PREAMBLE.to_string()));
        out.push(("tools".into(), build_tools(&input.selected_tools)));
        out.push(("rules".into(), build_rules(&input.selected_tools)));
    }
    if let Some(a) = input.append {
        out.push(("addendum".into(), a.to_string()));
    }
    if !input.context_files.is_empty() {
        out.push((
            "project_context".into(),
            render_project_context(&input.context_files),
        ));
    }
    let skills = input.skills.trim();
    if !skills.is_empty() {
        out.push(("skills".into(), skills.to_string()));
    }
    out.push(("cwd".into(), input.cwd.replace('\\', "/")));
    // E5S9: the `mcp_servers` section lands last (upstream: the mcp
    // extension adds it to the section map in `before_agent_start`, after
    // the base sections incl. `cwd`).
    if let Some(s) = input
        .mcp_servers
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(("mcp_servers".into(), s.to_string()));
    }
    out
}

/// The rendered prompt (upstream `getSystemMessageText`): the preamble text
/// then the wrapped sections, blank-line-joined, empties dropped.
pub fn render(input: &PromptInput) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (name, content) in section_map(input) {
        if name == "preamble" {
            if !content.is_empty() {
                parts.push(content);
            }
        } else if !content.is_empty() {
            parts.push(format!("<{name}>\n{content}\n</{name}>"));
        }
    }
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_run_renders_the_upstream_shape() {
        let cwd = PathBuf::from("/proj");
        let agent = PathBuf::from("/agent");
        let files = discover_context_files(&cwd, &agent);
        assert!(files.is_empty(), "no fixtures here: {files:?}");
        let in_ = PromptInput {
            custom_preamble: None,
            append: None,
            selected_tools: vec!["read".into(), "bash".into(), "edit".into(), "write".into()],
            skills: String::new(),
            context_files: Vec::new(),
            mcp_servers: None,
            cwd: "/proj",
        };
        let out = render(&in_);
        assert!(out.starts_with(PREAMBLE), "preamble first: {out}");
        // The upstream section order + wraps.
        let order = [
            "<tools>", "</tools>", "<rules>", "</rules>", "<cwd>", "</cwd>",
        ];
        let mut last = 0;
        for needle in order {
            let i = out[last..]
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} not after {last} in: {out}"));
            last = last + i;
        }
        assert!(out.contains("- read: Read file contents"));
        assert!(out.contains("- bash: Execute bash commands (ls, grep, find, etc.)"));
        assert!(out.contains("- edit: Make precise file edits with exact text replacement, including multiple disjoint edits in one call"));
        assert!(out.contains("- write: Create or overwrite files"));
        assert!(out.contains("Additional tools may be available."));
        // The rules: the bash-only file-ops rule (no grep/find/ls yet),
        // the four tools' guidelines in selection order, the two closers.
        let rules_start = out.find("<rules>").unwrap() + "<rules>".len();
        let rules_end = out.find("</rules>").unwrap();
        let lines: Vec<&str> = out[rules_start..rules_end].trim().split('\n').collect();
        assert_eq!(lines[0], "- Use bash for file operations like ls, rg, find");
        assert_eq!(
            lines[1],
            "- Use read to examine files instead of cat or sed."
        );
        assert_eq!(
            lines[2],
            "- You can inspect PI_* environment variables for current model and session details."
        );
        assert_eq!(
            lines[3],
            "- Use edit for targeted changes. Batch changes to one file in a single call."
        );
        assert_eq!(
            lines[4],
            "- Each edits[].oldText must exactly and uniquely match the original file. Keep matches short and non-overlapping; merge nearby changes without including large unchanged regions."
        );
        assert_eq!(
            lines[5],
            "- Use write only for new files or complete rewrites."
        );
        assert_eq!(lines[6], "- Be concise in your responses");
        assert_eq!(
            lines[7],
            "- Show file paths clearly when working with files"
        );
        assert_eq!(lines.len(), 8);
        // The cwd wrap.
        assert!(out.ends_with("<cwd>\n/proj\n</cwd>"));
        // No context/skills sections when there is nothing to render.
        assert!(!out.contains("<project_context>"));
        assert!(!out.contains("<skills>"));
    }

    #[test]
    fn context_file_walk_global_first_then_ancestors_deduped() {
        let tmp = std::env::temp_dir().join(format!("pi-rust-prompt-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cwd = tmp.join("a").join("b");
        let agent = tmp.join("agent");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(agent.join("AGENTS.md"), "global").unwrap();
        std::fs::write(cwd.join("CLAUDE.md"), "nearest").unwrap();
        std::fs::write(cwd.parent().unwrap().join("AGENTS.md"), "mid").unwrap();
        let files = discover_context_files(&cwd, &agent);
        let names: Vec<String> = files
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["AGENTS.md", "AGENTS.md", "CLAUDE.md"]);
        let contents: Vec<&str> = files.iter().map(|(_, c)| c.as_str()).collect();
        // Global first, then the ancestor walk farthest-first (upstream
        // unshift order — the cwd's own file comes last).
        assert_eq!(contents, vec!["global", "mid", "nearest"]);
        // The candidate order: AGENTS.override.md beats AGENTS.md in one dir.
        std::fs::write(cwd.join("AGENTS.override.md"), "override").unwrap();
        let files = discover_context_files(&cwd, &agent);
        assert_eq!(
            files.last().unwrap().1,
            "override",
            "override wins over the dir's CLAUDE.md"
        );
        // BOM stripped.
        std::fs::write(agent.join("AGENTS.md"), "\u{feff}global").unwrap();
        assert_eq!(discover_context_files(&cwd, &agent)[0].1, "global");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn system_and_append_prompt_discovery_trust_gate() {
        let tmp = std::env::temp_dir().join(format!("pi-rust-prompt-sys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cwd = tmp.join("proj");
        let agent = tmp.join("agent");
        std::fs::create_dir_all(cwd.join(".pi")).unwrap();
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(cwd.join(".pi").join("SYSTEM.md"), "project sys").unwrap();
        std::fs::write(agent.join("SYSTEM.md"), "global sys").unwrap();
        std::fs::write(cwd.join(".pi").join("APPEND_SYSTEM.md"), "project append").unwrap();
        std::fs::write(agent.join("APPEND_SYSTEM.md"), "global append").unwrap();
        // Untrusted project: the .pi/ files are ignored, the globals win.
        assert_eq!(
            discover_system_prompt(&cwd, &agent, false).unwrap().1,
            "global sys"
        );
        assert_eq!(
            discover_append_system_prompt(&cwd, &agent, false).unwrap(),
            "global append"
        );
        // Trusted: the project files win.
        assert_eq!(
            discover_system_prompt(&cwd, &agent, true).unwrap().1,
            "project sys"
        );
        assert_eq!(
            discover_append_system_prompt(&cwd, &agent, true).unwrap(),
            "project append"
        );
        // A missing project file falls back to the global when trusted.
        std::fs::remove_file(cwd.join(".pi").join("SYSTEM.md")).unwrap();
        assert_eq!(
            discover_system_prompt(&cwd, &agent, true).unwrap().1,
            "global sys"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn custom_preamble_replaces_prompt_and_drops_tools_rules() {
        let in_ = PromptInput {
            custom_preamble: Some("My custom agent."),
            append: Some("extra line"),
            selected_tools: vec!["bash".into()],
            skills: String::new(),
            context_files: Vec::new(),
            mcp_servers: None,
            cwd: "/p",
        };
        let out = render(&in_);
        assert!(out.starts_with("My custom agent."));
        assert!(!out.contains("<tools>"), "{out}");
        assert!(!out.contains("<rules>"), "{out}");
        assert!(out.contains("<addendum>\nextra line\n</addendum>"), "{out}");
    }

    /// E5S9: the `mcp_servers` section renders last (after `cwd`, upstream
    /// section-map order) and only when a server has indirect tools.
    #[test]
    fn mcp_servers_section_renders_last_when_present() {
        let in_ = PromptInput {
            custom_preamble: None,
            append: None,
            selected_tools: vec!["read".into()],
            skills: String::new(),
            context_files: Vec::new(),
            mcp_servers: Some(
                "MCP servers whose tools are not declared to you. Call the tools of `codemode` servers from codemode scripts.\n- mcp__docs (codemode): Docs server"
                    .to_string(),
            ),
            cwd: "/proj",
        };
        let out = render(&in_);
        assert!(out.contains("<mcp_servers>\n"), "{out}");
        assert!(out.contains("- mcp__docs (codemode): Docs server"), "{out}");
        // The section lands after `cwd` (the last base section).
        let cwd_pos = out.find("<cwd>").unwrap();
        let mcp_pos = out.find("<mcp_servers>").unwrap();
        assert!(mcp_pos > cwd_pos, "{out}");
        // Absent when no server has indirect tools.
        let mut in2 = in_;
        in2.mcp_servers = None;
        assert!(!render(&in2).contains("mcp_servers"));
    }

    #[test]
    fn resolve_prompt_input_file_vs_literal() {
        let d = std::env::temp_dir().join(format!(
            "pi-rust-prompt-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        // An existing path resolves to its contents (BOM stripped).
        let f = d.join("sp.txt");
        std::fs::write(&f, "\u{feff}FILE BODY").unwrap();
        assert_eq!(resolve_prompt_input(f.to_str().unwrap()), "FILE BODY");
        // Anything else is the literal text.
        assert_eq!(resolve_prompt_input("plain text"), "plain text");
        // A path that does not exist is also the literal text.
        assert_eq!(
            resolve_prompt_input(d.join("missing.txt").to_str().unwrap()),
            d.join("missing.txt").to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
