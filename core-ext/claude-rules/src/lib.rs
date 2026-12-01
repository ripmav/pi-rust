//! The `claude-rules` core extension (WP-1213, ADR 0005): the third
//! port of the six bridge-matrix examples — the upstream
//! `packages/coding-agent/examples/extensions/claude-rules.ts`,
//! byte-parity on its observable surface. It is the
//! **file-I/O + prompt-injection reference port**: the next ports
//! (WP-1214–1216) copy its session-state pattern — state written on
//! `session_start`, read on a later `before_agent_start`.
//!
//! - Subscribes `session_start` and `before_agent_start` (the
//!   original's two `pi.on`s); registers no tools.
//! - **The walk** (`session_start`): the original's EXACT recursive
//!   scan of `<ctx.cwd>/.claude/rules` — `read_dir` order (the OS
//!   dirent order, UNSORTED: the original's `readdirSync` order, so
//!   the system prompt stays a function of the same file set),
//!   depth-first in entry order; DIRECTORIES recurse, REGULAR FILES
//!   are listed when the name ends in `.md` (case-sensitive — the
//!   original's `name.endsWith(".md")`, so `.MD` is out and a file
//!   named exactly `.md` or a hidden `.hidden.md` is in); SYMLINKS
//!   (to files or dirs) and every other dirent type are skipped and
//!   never followed (the original's `withFileTypes` checks `isDir`/
//!   `isFile` on the dirent alone). A missing dir yields the empty
//!   list (the original's `existsSync` guard): no notify, no
//!   injection. File CONTENTS are never read — the list is file
//!   NAMES (the agent loads a rule with the read tool), so an
//!   unreadable, huge or non-UTF-8 `.md` file is listed like any
//!   other by name.
//! - **The state** (the reference pattern): the collected
//!   rules-dir-relative paths (slash-joined, e.g.
//!   `frontend/style.md`) in the extension's `user_data`-backed
//!   instance field — a `Mutex<Vec<String>>` written on every
//!   `session_start` (rescanned unconditionally, the original's
//!   closure re-assignment) and read on `before_agent_start`. The
//!   original's `rulesDir` closure variable is dead state (assigned,
//!   never read) — not ported.
//! - **The notify**: when the scan finds rules, the original's EXACT
//!   `ui.notify` — `Found N rule(s) in .claude/rules/`, kind
//!   `info`; no rules (absent or empty dir) → no notify.
//! - **The injection** (`before_agent_start`): no rules → no
//!   decision; rules → the original's EXACT append to
//!   `event.systemPrompt` (the upstream getter; the port's
//!   `event.system_prompt`, filled from the command's top-level
//!   `systemPrompt` field by the shared dispatch core — the 1:1 map
//!   of the original's `event.systemPrompt + …`):
//!   `"\n\n## Project Rules\n\nThe following project rules are
//!   available in .claude/rules/:\n\n"` + one
//!   `- .claude/rules/<relative path>` bullet per file, joined by
//!   newlines in walk order + `"\n\nWhen working on tasks related to
//!   these rules, use the read tool to load the relevant rule files
//!   for guidance.\n"`.
//!
//! Documented walk divergences (unreachable by any e2e fixture —
//! they need a permission-denied or non-UTF-8 entry): an unreadable
//! SUBDIRECTORY makes the original's `readdirSync` THROW (the scan
//! aborts, the previous state stands — `[]` on a fresh session);
//! the port skips the unreadable subtree and keeps walking
//! (strictly more robust, identical output for every readable dir
//! set). A non-UTF-8 file NAME is rendered by the original with
//! lossy coercion; the port skips it (a list bullet cannot carry
//! the bytes).
//!
//! The entry is the ABI symbol `pi_ext_core_init_v2` (see
//! `docs/core-extension-abi.md`).

use pi_ext::core::{PiCoreApi, PI_EXT_CORE_API_VERSION};
use pi_ext::pi::{
    BeforeAgentStartEvent, BeforeAgentStartResult, Extension, ExtensionContext, NotifyKind, Pi,
    SessionStartEvent,
};
use std::path::Path;
use std::sync::Mutex;

/// The injection header (the original's template literal, byte for
/// byte) — appended to the current system prompt, before the file
/// list.
const PROJECT_RULES_HEADER: &str =
    "\n\n## Project Rules\n\nThe following project rules are available in .claude/rules/:\n\n";
/// The injection footer (the original's template literal, byte for
/// byte) — after the file list.
const PROJECT_RULES_FOOTER: &str =
    "\n\nWhen working on tasks related to these rules, use the read tool to load the relevant rule files for guidance.\n";

/// The extension: the `user_data`-backed state (the extension
/// instance the core target stores behind the ABI pointer) is the
/// scan result, carried from `session_start` to
/// `before_agent_start`.
struct ClaudeRules {
    /// The `session_start` scan result: the rules-dir-relative `.md`
    /// paths in walk order (the original's closure `ruleFiles`).
    /// Written on every `session_start`, read on
    /// `before_agent_start`. `Mutex` because the handlers run
    /// `&self` on host threads (the `Extension: Send + Sync`
    /// contract).
    rule_files: Mutex<Vec<String>>,
}

impl Default for ClaudeRules {
    fn default() -> Self {
        Self {
            rule_files: Mutex::new(Vec::new()),
        }
    }
}

impl Extension for ClaudeRules {
    fn events(&self) -> Vec<&'static str> {
        vec!["session_start", "before_agent_start"]
    }

    fn on_session_start(&self, _pi: &Pi, _event: &SessionStartEvent, ctx: &ExtensionContext) {
        // The original: `path.join(ctx.cwd, ".claude", "rules")`,
        // rescanned unconditionally on every session start.
        let rules_dir = Path::new(&ctx.cwd).join(".claude").join("rules");
        let files = find_markdown_files(&rules_dir);
        *self.rule_files.lock().unwrap_or_else(|e| e.into_inner()) = files.clone();
        // The original's notify: only when rules were found.
        if !files.is_empty() {
            ctx.ui.notify(
                &format!("Found {} rule(s) in .claude/rules/", files.len()),
                Some(NotifyKind::Info),
            );
        }
    }

    fn on_before_agent_start(
        &self,
        _pi: &Pi,

        event: &BeforeAgentStartEvent,
        _ctx: &ExtensionContext,
    ) -> Option<BeforeAgentStartResult> {
        let files = self
            .rule_files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // The original's early return: nothing to list, no change.
        if files.is_empty() {
            return None;
        }
        let rules_list = files
            .iter()
            .map(|f| format!("- .claude/rules/{f}"))
            .collect::<Vec<_>>()
            .join("\n");
        // The original: `event.systemPrompt + <section>` — the
        // upstream getter, filled from the command's top-level
        // `systemPrompt` field (the core always sends it).
        let base = event.system_prompt.clone().unwrap_or_default();
        Some(BeforeAgentStartResult {
            messages: None,
            system_prompt: Some(format!(
                "{base}{PROJECT_RULES_HEADER}{rules_list}{PROJECT_RULES_FOOTER}"
            )),
            sections: None,
        })
    }
}

/// The original's `findMarkdownFiles`: the recursive `.md` walk
/// (see the module docs for the replicated semantics). Returns the
/// rules-dir-relative paths (slash-joined) in walk order.
fn find_markdown_files(dir: &Path) -> Vec<String> {
    let mut results = Vec::new();
    walk(dir, "", &mut results);
    results
}

fn walk(dir: &Path, base: &str, results: &mut Vec<String>) {
    // The original's `!fs.existsSync(dir)` guard: a missing (or
    // unopenable) dir yields the empty list — no notify, no
    // injection.
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // `readdirSync({ withFileTypes: true })`: OS dirent order
    // (UNSORTED — parity, not a choice) and depth-first in entry
    // order.
    for entry in entries.flatten() {
        // Dirent types only (the original's `isDirectory()` /
        // `isFile()`): a symlink is NEITHER — skipped, never
        // followed.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue; // a non-UTF-8 name cannot be a list bullet (module docs)
        };
        let relative = if base.is_empty() {
            name.to_string()
        } else {
            format!("{base}/{name}")
        };
        if file_type.is_dir() {
            walk(&entry.path(), &relative, results);
        } else if file_type.is_file() && name.ends_with(".md") {
            results.push(relative);
        }
    }
}

/// The ABI entry (v1).
///
/// # Safety
/// The host must pass a NULL or valid `PiCoreApi` it keeps valid for
/// the init call (the `pi_ext::core::init` contract).
#[no_mangle]
pub unsafe extern "C" fn pi_ext_core_init_v2(api: *const PiCoreApi) -> i32 {
    debug_assert_eq!(PI_EXT_CORE_API_VERSION, 2);
    // SAFETY: the caller's contract (see the `# Safety` section).
    pi_ext::core::init(api, ClaudeRules::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_ext::pi::ExtensionUI;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    /// A `pi` for the direct handler calls (the `NullTransport` no-op
    /// stand-in — the handlers under test take no `pi` action).
    fn test_pi() -> Pi {
        Pi::new(
            ExtensionContext::default(),
            Box::new(pi_ext::pi::NullTransport),
        )
    }

    fn tmp_proj(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pi-rust-claude-rules-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ctx_for(cwd: &str, ui: Arc<RecUi>) -> ExtensionContext {
        ExtensionContext {
            mode: "print".to_string(),
            has_ui: false,
            cwd: cwd.to_string(),
            session_name: None,
            model: None,
            thinking_level: None,
            ui,
        }
    }

    fn session_start_event() -> SessionStartEvent {
        SessionStartEvent {
            kind: "session_start".into(),
            reason: None,
            previous_session_file: None,
            entries: None,
        }
    }

    fn before_agent_start_event(system_prompt: Option<&str>) -> BeforeAgentStartEvent {
        BeforeAgentStartEvent {
            kind: "before_agent_start".into(),
            message_type: Some("user".into()),
            prompt: Some("hi".into()),
            images: None,
            message: None,
            system_prompt: system_prompt.map(str::to_string),
            system_prompt_options: None,
        }
    }

    /// Records `ui.notify` calls (message + kind); every other UI
    /// method is the headless no-op.
    struct RecUi {
        notifies: std::sync::Mutex<Vec<(String, Option<NotifyKind>)>>,
    }

    impl RecUi {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                notifies: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    impl ExtensionUI for RecUi {
        fn notify(&self, message: &str, kind: Option<NotifyKind>) {
            self.notifies
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((message.to_string(), kind));
        }
        fn select(
            &self,
            _title: &str,
            _options: &[String],
            _opts: &pi_ext::pi::UiDialogOptions,
        ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
            Box::pin(async { None })
        }
        fn confirm(
            &self,
            _title: &str,
            _message: &str,
            _opts: &pi_ext::pi::UiDialogOptions,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
            Box::pin(async { false })
        }
        fn input(
            &self,
            _title: &str,
            _placeholder: Option<&str>,
            _opts: &pi_ext::pi::UiDialogOptions,
        ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
            Box::pin(async { None })
        }
        fn editor(
            &self,
            _title: &str,
            _prefill: Option<&str>,
        ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
            Box::pin(async { None })
        }
        fn custom(
            &self,
            _factory: pi_ext::pi::PaneFactory,
            _blocked: Option<pi_ext::wire::PaneBlocked>,
        ) -> Pin<Box<dyn Future<Output = Option<serde_json::Value>> + Send + '_>> {
            Box::pin(async { None })
        }
        fn set_status(&self, _key: &str, _text: Option<&str>) {}
        fn set_title(&self, _title: &str) {}
        fn set_editor_text(&self, _text: &str) {}
    }

    /// The walk parity: the filter (`.md` only, case-sensitive, a
    /// bare `.md` and hidden names in), the recursion, the non-`.md`
    /// exclusions. Order is the OS dirent order (the original's
    /// `readdirSync` order), so the multi-file case asserts the SET
    /// and the count; the single-file cases pin the exact string.
    #[test]
    fn walk_matches_the_original_semantics() {
        let proj = tmp_proj("walk");
        let rules = proj.join(".claude/rules");
        std::fs::create_dir_all(rules.join("frontend/css")).unwrap();
        std::fs::create_dir_all(rules.join("empty-dir")).unwrap();
        std::fs::write(rules.join("api.md"), "a").unwrap();
        std::fs::write(rules.join(".hidden.md"), "h").unwrap();
        std::fs::write(rules.join(".md"), "dot-md").unwrap();
        std::fs::write(rules.join("notes.txt"), "t").unwrap();
        std::fs::write(rules.join("UPPER.MD"), "u").unwrap();
        std::fs::write(rules.join("frontend/style.md"), "s").unwrap();
        std::fs::write(rules.join("frontend/css/theme.md"), "c").unwrap();
        std::fs::write(rules.join("frontend/README.md.bak"), "b").unwrap();
        let files = find_markdown_files(&rules);
        let mut set: std::collections::BTreeSet<&str> = files.iter().map(String::as_str).collect();
        for want in [
            ".hidden.md",
            ".md",
            "api.md",
            "frontend/css/theme.md",
            "frontend/style.md",
        ] {
            assert!(set.remove(want), "missing {want:?} in {files:?}");
        }
        assert!(set.is_empty(), "unexpected entries: {set:?}");
        // The single-file set (the original T5 fixture): the exact
        // relative path.
        let proj_one = tmp_proj("walk-one");
        let one = proj_one.join(".claude/rules");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::write(one.join("testing.md"), "# Testing\nAlways run tests.\n").unwrap();
        assert_eq!(find_markdown_files(&one), vec!["testing.md".to_string()]);
        let _ = std::fs::remove_dir_all(&proj);
        let _ = std::fs::remove_dir_all(&proj_one);
    }

    /// Absent dir and empty rules dir: no files (no notify, no
    /// injection — the WP acceptance).
    #[test]
    fn walk_missing_and_empty_dir_yield_no_files() {
        let proj = tmp_proj("empty");
        // Absent:
        assert!(find_markdown_files(&proj.join(".claude/rules")).is_empty());
        // Empty dir:
        let rules = proj.join(".claude/rules");
        std::fs::create_dir_all(&rules).unwrap();
        assert!(find_markdown_files(&rules).is_empty());
        // Non-`.md` files only:
        std::fs::write(rules.join("notes.txt"), "x").unwrap();
        assert!(find_markdown_files(&rules).is_empty());
        let _ = std::fs::remove_dir_all(&proj);
    }

    /// Symlinks (to a file, to a dir, broken) are skipped and never
    /// followed — the original's dirent-type semantics.
    #[cfg(unix)]
    #[test]
    fn walk_skips_symlinks_the_original_way() {
        use std::os::unix::fs::symlink;
        let proj = tmp_proj("symlink");
        let rules = proj.join(".claude/rules");
        std::fs::create_dir_all(rules.join("real")).unwrap();
        std::fs::write(rules.join("real/inner.md"), "i").unwrap();
        std::fs::write(rules.join("api.md"), "a").unwrap();
        symlink(rules.join("api.md"), rules.join("link.md")).unwrap();
        symlink(rules.join("real"), rules.join("dirlink")).unwrap();
        symlink(rules.join("nope.md"), rules.join("broken.md")).unwrap();
        let files = find_markdown_files(&rules);
        let mut set: std::collections::BTreeSet<&str> = files.iter().map(String::as_str).collect();
        assert!(set.remove("api.md"));
        assert!(set.remove("real/inner.md"), "{files:?}");
        assert!(
            set.is_empty(),
            "a symlink must not be listed or followed: {set:?}"
        );
        let _ = std::fs::remove_dir_all(&proj);
    }

    /// The injection, byte for byte (the original's template
    /// literal): the header, one `- .claude/rules/<file>` bullet per
    /// line in walk order, the footer — appended to the CURRENT
    /// prompt (`event.system_prompt`).
    #[test]
    fn injection_is_the_originals_byte_for_byte() {
        let ui = RecUi::new();
        let ext = ClaudeRules::default();
        let base = "BASE PROMPT";
        let event = before_agent_start_event(Some(base));

        // The single file (the original T5 fixture):
        *ext.rule_files.lock().unwrap() = vec!["testing.md".to_string()];
        let r = ext
            .on_before_agent_start(&test_pi(), &event, &ctx_for("/tmp", ui.clone()))
            .expect("rules must inject");
        assert_eq!(
            r,
            BeforeAgentStartResult {
                messages: None,
                system_prompt: Some(
                    "BASE PROMPT\n\n## Project Rules\n\nThe following project rules are available in .claude/rules/:\n\n- .claude/rules/testing.md\n\nWhen working on tasks related to these rules, use the read tool to load the relevant rule files for guidance.\n"
                        .to_string()
                ),
                sections: None,
            }
        );

        // The multi-file list: bullets in WALK order (the state's
        // order, verbatim).
        *ext.rule_files.lock().unwrap() =
            vec!["api.md".to_string(), "frontend/style.md".to_string()];
        let r = ext
            .on_before_agent_start(&test_pi(), &event, &ctx_for("/tmp", ui.clone()))
            .unwrap();
        assert_eq!(
            r.system_prompt.as_deref(),
            Some(
                "BASE PROMPT\n\n## Project Rules\n\nThe following project rules are available in .claude/rules/:\n\n- .claude/rules/api.md\n- .claude/rules/frontend/style.md\n\nWhen working on tasks related to these rules, use the read tool to load the relevant rule files for guidance.\n"
            )
        );

        // A command without a top-level prompt (the core always
        // sends one): the section alone, no `undefined` artifact.
        let no_base = before_agent_start_event(None);
        let r = ext
            .on_before_agent_start(&test_pi(), &no_base, &ctx_for("/tmp", ui))
            .unwrap();
        assert!(r
            .system_prompt
            .as_deref()
            .unwrap()
            .starts_with("\n\n## Project Rules"));
    }

    /// No rules → no decision (the original's early return: nothing
    /// changes, the core keeps the prompt as-is).
    #[test]
    fn no_rules_no_decision() {
        let ui = RecUi::new();
        let ext = ClaudeRules::default();
        assert_eq!(
            ext.on_before_agent_start(
                &test_pi(),
                &before_agent_start_event(Some("B")),
                &ctx_for("/tmp", ui)
            ),
            None
        );
    }

    /// `session_start` → state → `before_agent_start` (the reference
    /// pattern), with the original's exact notify: found → ONE
    /// notify + the injection; rescanned absent → state cleared, no
    /// second notify, no injection.
    #[test]
    fn session_start_scans_notifies_and_carries_the_state() {
        let proj = tmp_proj("carry");
        let rules = proj.join(".claude/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("testing.md"), "# Testing\nAlways run tests.\n").unwrap();

        let ui = RecUi::new();
        let ext = ClaudeRules::default();
        let cwd = proj.to_str().unwrap();

        // The scan finds one rule: the exact notify + the state.
        ext.on_session_start(
            &test_pi(),
            &session_start_event(),
            &ctx_for(cwd, ui.clone()),
        );
        {
            let calls = ui.notifies.lock().unwrap();
            assert_eq!(calls.len(), 1, "exactly one notify for a non-empty scan");
            assert_eq!(calls[0].0, "Found 1 rule(s) in .claude/rules/");
            assert_eq!(calls[0].1, Some(NotifyKind::Info));
        }
        let event = before_agent_start_event(Some("B"));
        let r = ext
            .on_before_agent_start(&test_pi(), &event, &ctx_for(cwd, ui.clone()))
            .expect("the scanned rule must be injected");
        assert!(r
            .system_prompt
            .as_deref()
            .unwrap()
            .contains("- .claude/rules/testing.md"));

        // The rescan (absent dir) CLEARS the state: no second notify,
        // no injection.
        let empty = tmp_proj("carry-empty");
        let empty_cwd = empty.to_str().unwrap();
        ext.on_session_start(
            &test_pi(),
            &session_start_event(),
            &ctx_for(empty_cwd, ui.clone()),
        );
        assert_eq!(
            ui.notifies.lock().unwrap().len(),
            1,
            "no notify for the empty rescan"
        );
        assert_eq!(
            ext.on_before_agent_start(&test_pi(), &event, &ctx_for(empty_cwd, ui)),
            None
        );

        let _ = std::fs::remove_dir_all(&proj);
        let _ = std::fs::remove_dir_all(&empty);
    }
}
