//! A port of the upstream `plan-mode/utils.ts` — the pure plan-mode
//! utilities: the bash allowlist (`isSafeCommand` over the original's
//! 33 destructive patterns — 32 JS regexes + the hand-written output-
//! redirect check — and 50 safe ones), the todo extraction (the last
//! `Plan:` section), the `[DONE:n]` step tracking, the step-text
//! cleaning and the whole-plan completion phrasing.
//!
//! The regexes are copied VERBATIM from the original into the `regex`
//! crate (one per pattern, case-insensitivity per the original's `i`
//! flag). Two semantic notes (documented deltas, both on
//! non-ASCII/exotic input only — the upstream test matrix is ASCII):
//! - the redirect pattern `/(^|[^<])>(?!>)/` uses a negative lookahead,
//!   which the `regex` crate has no support for — it is hand-written
//!   ([`has_output_redirect`]) with the same character semantics;
//! - JS `\b` is ASCII word-boundary, the `regex` crate's is Unicode —
//!   identical for ASCII command text (a non-ASCII word char adjacent
//!   to a pattern word would differ; shell commands are ASCII in
//!   practice).

use std::sync::OnceLock;

use regex::Regex;

// =====================================================================
// the bash allowlist (utils.ts DESTRUCTIVE_PATTERNS / SAFE_PATTERNS)
// =====================================================================

/// The original's destructive patterns (case-insensitive, verbatim
/// sources; the two redirect patterns are hand-written — see the module
/// doc).
fn destructive_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"\brm\b",
            r"\brmdir\b",
            r"\bmv\b",
            r"\bcp\b",
            r"\bmkdir\b",
            r"\btouch\b",
            r"\bchmod\b",
            r"\bchown\b",
            r"\bchgrp\b",
            r"\bln\b",
            r"\btee\b",
            r"\btruncate\b",
            r"\bdd\b",
            r"\bshred\b",
            r">>",
            r"\bnpm\s+(install|uninstall|update|ci|link|publish)",
            r"\byarn\s+(add|remove|install|publish)",
            r"\bpnpm\s+(add|remove|install|publish)",
            r"\bpip\s+(install|uninstall)",
            r"\bapt(-get)?\s+(install|remove|purge|update|upgrade)",
            r"\bbrew\s+(install|uninstall|upgrade)",
            r"\bgit\s+(add|commit|push|pull|merge|rebase|reset|checkout|branch\s+-[dD]|stash|cherry-pick|revert|tag|init|clone)",
            r"\bsudo\b",
            r"\bsu\b",
            r"\bkill\b",
            r"\bpkill\b",
            r"\bkillall\b",
            r"\breboot\b",
            r"\bshutdown\b",
            r"\bsystemctl\s+(start|stop|restart|enable|disable)",
            r"\bservice\s+\S+\s+(start|stop|restart)",
            r"\b(vim?|nano|emacs|code|subl)\b",
        ]
        .iter()
        .map(|p| Regex::new(&format!("(?i){p}")).expect("plan-mode pattern"))
        .collect()
    })
}

/// The original's safe patterns (anchored `^\s*…`; the original's `i`
/// flags map to `(?i)`).
fn safe_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        // (source, case-insensitive)
        [
            (r"^\s*cat\b", false),
            (r"^\s*head\b", false),
            (r"^\s*tail\b", false),
            (r"^\s*less\b", false),
            (r"^\s*more\b", false),
            (r"^\s*grep\b", false),
            (r"^\s*find\b", false),
            (r"^\s*ls\b", false),
            (r"^\s*pwd\b", false),
            (r"^\s*echo\b", false),
            (r"^\s*printf\b", false),
            (r"^\s*wc\b", false),
            (r"^\s*sort\b", false),
            (r"^\s*uniq\b", false),
            (r"^\s*diff\b", false),
            (r"^\s*file\b", false),
            (r"^\s*stat\b", false),
            (r"^\s*du\b", false),
            (r"^\s*df\b", false),
            (r"^\s*tree\b", false),
            (r"^\s*which\b", false),
            (r"^\s*whereis\b", false),
            (r"^\s*type\b", false),
            (r"^\s*env\b", false),
            (r"^\s*printenv\b", false),
            (r"^\s*uname\b", false),
            (r"^\s*whoami\b", false),
            (r"^\s*id\b", false),
            (r"^\s*date\b", false),
            (r"^\s*cal\b", false),
            (r"^\s*uptime\b", false),
            (r"^\s*ps\b", false),
            (r"^\s*top\b", false),
            (r"^\s*htop\b", false),
            (r"^\s*free\b", false),
            (
                r"^\s*git\s+(status|log|diff|show|branch|remote|config\s+--get)",
                true,
            ),
            (r"^\s*git\s+ls-", true),
            (r"^\s*npm\s+(list|ls|view|info|search|outdated|audit)", true),
            (r"^\s*yarn\s+(list|info|why|audit)", true),
            (r"^\s*node\s+--version", true),
            (r"^\s*python\s+--version", true),
            (r"^\s*curl\s", true),
            (r"^\s*wget\s+-O\s*-", true),
            (r"^\s*jq\b", false),
            (r"^\s*sed\s+-n", true),
            (r"^\s*awk\b", false),
            (r"^\s*rg\b", false),
            (r"^\s*fd\b", false),
            (r"^\s*bat\b", false),
            (r"^\s*eza\b", false),
        ]
        .iter()
        .map(|(p, ci)| {
            let pat = if *ci {
                format!("(?i){p}")
            } else {
                p.to_string()
            };
            Regex::new(&pat).expect("plan-mode pattern")
        })
        .collect()
    })
}

/// The original's `/(^|[^<])>(?!>)/` (a `>` that is not part of `>>`
/// and not directly preceded by `<` — an output redirect): hand-written
/// because the `regex` crate has no lookahead.
fn has_output_redirect(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    chars.iter().enumerate().any(|(i, &c)| {
        c == '>' && (i == 0 || chars[i - 1] != '<') && (i + 1 >= chars.len() || chars[i + 1] != '>')
    })
}

/// `isSafeCommand` (utils.ts): safe only when no destructive pattern
/// matches AND a safe pattern does (a command that is merely not
/// destructive is still blocked).
pub fn is_safe_command(command: &str) -> bool {
    let destructive =
        destructive_patterns().iter().any(|p| p.is_match(command)) || has_output_redirect(command);
    let safe = safe_patterns().iter().any(|p| p.is_match(command));
    !destructive && safe
}

// =====================================================================
// todos (utils.ts TodoItem / extractTodoItems / extractDoneSteps /
// markCompletedSteps / allStepsComplete / cleanStepText)
// =====================================================================

/// A plan step (upstream `TodoItem`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TodoItem {
    pub step: usize,
    pub text: String,
    pub completed: bool,
}

/// `cleanStepText` (utils.ts): strip bold/italic, code, a leading
/// action word ("Run the …" → "…"), collapse whitespace, capitalize
/// the first letter. Keeps the full text (the widget truncates).
pub fn clean_step_text(text: &str) -> String {
    static BOLD: OnceLock<Regex> = OnceLock::new();
    static CODE: OnceLock<Regex> = OnceLock::new();
    static ACTION: OnceLock<Regex> = OnceLock::new();
    static WS: OnceLock<Regex> = OnceLock::new();
    let bold = BOLD.get_or_init(|| Regex::new(r"\*{1,2}([^*]+)\*{1,2}").unwrap());
    let code = CODE.get_or_init(|| Regex::new(r"`([^`]+)`").unwrap());
    let action = ACTION
        .get_or_init(|| {
            Regex::new(
                r"(?i)^(Use|Run|Execute|Create|Write|Read|Check|Verify|Update|Modify|Add|Remove|Delete|Install)\s+(the\s+)?",
            )
            .unwrap()
        });
    let ws = WS.get_or_init(|| Regex::new(r"\s+").unwrap());
    let cleaned = bold.replace_all(text, "$1");
    let cleaned = code.replace_all(&cleaned, "$1");
    let cleaned = action.replace(&cleaned, "");
    let cleaned = ws.replace_all(&cleaned, " ").trim().to_string();
    // JS `charAt(0).toUpperCase()` — the first char, upper-cased.
    let mut chars = cleaned.chars();
    match chars.next() {
        Some(c) => {
            let mut out = String::new();
            out.extend(c.to_uppercase());
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

/// `extractTodoItems` (utils.ts): the numbered items after the LAST
/// `Plan:` header (a draft in a thinking block can precede the visible
/// plan — the last section wins); skips short items and `/`/`-`
/// items; `step` is 1-based in extraction order.
pub fn extract_todo_items(message: &str) -> Vec<TodoItem> {
    static HEADER: OnceLock<Regex> = OnceLock::new();
    static NUMBERED: OnceLock<Regex> = OnceLock::new();
    static TRAIL: OnceLock<Regex> = OnceLock::new();
    let header = HEADER.get_or_init(|| Regex::new(r"(?i)\*{0,2}Plan:\*{0,2}\s*\n").unwrap());
    let numbered = NUMBERED.get_or_init(|| Regex::new(r"(?m)^\s*(\d+)[.)]\s+(.+)$").unwrap());
    let trail = TRAIL.get_or_init(|| Regex::new(r"\*{1,2}$").unwrap());
    let mut items: Vec<TodoItem> = Vec::new();
    let headers: Vec<_> = header.find_iter(message).collect();
    if headers.is_empty() {
        return items;
    }
    let plan_section = &message[headers.last().unwrap().end()..];
    for m in numbered.captures_iter(plan_section) {
        let raw = m.get(2).expect("group 2").as_str();
        let text = trail.replace(raw.trim(), "").trim().to_string();
        // JS `text.length > 5` (UTF-16 units) — `chars().count()` is the
        // BMP-exact equivalent.
        if text.chars().count() > 5 && !text.starts_with('/') && !text.starts_with('-') {
            let cleaned = clean_step_text(&text);
            if cleaned.chars().count() > 3 {
                items.push(TodoItem {
                    step: items.len() + 1,
                    text: cleaned,
                    completed: false,
                });
            }
        }
    }
    items
}

/// `extractDoneSteps` (utils.ts): the `[DONE:n]` bracket variants
/// (incl. no-colon), the bare `Done: n`, and the adjacency-anchored
/// `Step n done/complete/…` phrasings (negations never match);
/// duplicates collapsed, order kept.
pub fn extract_done_steps(message: &str) -> Vec<usize> {
    static BRACKET: OnceLock<Regex> = OnceLock::new();
    static BARE: OnceLock<Regex> = OnceLock::new();
    static PROSE: OnceLock<Regex> = OnceLock::new();
    let bracket = BRACKET.get_or_init(|| Regex::new(r"(?i)\[DONE\s*:?\s*(\d+)\]").unwrap());
    let bare = BARE.get_or_init(|| Regex::new(r"(?i)\bDone\s*:\s*(\d+)\b").unwrap());
    let prose = PROSE.get_or_init(|| {
        Regex::new(r"(?i)\bStep\s*(\d+)\s+(?:is\s+)?(?:done|complete|completed|finished)\b")
            .unwrap()
    });
    let mut steps: Vec<usize> = Vec::new();
    for re in [bracket, bare, prose] {
        for m in re.captures_iter(message) {
            if let Ok(n) = m.get(1).expect("group 1").as_str().parse::<usize>() {
                if !steps.contains(&n) {
                    steps.push(n);
                }
            }
        }
    }
    steps
}

/// `markCompletedSteps` (utils.ts): mark the items for the steps found
/// in `text` that are not yet completed; returns the count of NEWLY
/// marked items.
pub fn mark_completed_steps(text: &str, items: &mut [TodoItem]) -> usize {
    let done = extract_done_steps(text);
    let mut marked = 0;
    for step in done {
        if let Some(item) = items.iter_mut().find(|t| t.step == step && !t.completed) {
            item.completed = true;
            marked += 1;
        }
    }
    marked
}

/// `allStepsComplete` (utils.ts): the whole-plan completion phrasings
/// (the fallback for a model that wraps up without `[DONE:n]` tags).
pub fn all_steps_complete(message: &str) -> bool {
    static R1: OnceLock<Regex> = OnceLock::new();
    static R2: OnceLock<Regex> = OnceLock::new();
    let r1 = R1.get_or_init(|| {
        Regex::new(
            r"(?i)(?:all|every)\s+steps?\s+(?:are|is\s+)?(?:done|complete|completed|finished)",
        )
        .unwrap()
    });
    let r2 = R2.get_or_init(|| {
        Regex::new(r"(?i)\b(?:the\s+)?plan\s+(?:is\s+)?(?:complete|completed|done)\b").unwrap()
    });
    r1.is_match(message) || r2.is_match(message)
}

// =====================================================================
// tests: the upstream vitest matrix (plan-mode-utils.test.ts), 1:1
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // ---- isSafeCommand: safe commands ----
    #[test]
    fn allows_basic_read_commands() {
        assert!(is_safe_command("ls -la"));
        assert!(is_safe_command("cat file.txt"));
        assert!(is_safe_command("head -n 10 file.txt"));
        assert!(is_safe_command("tail -f log.txt"));
        assert!(is_safe_command("grep pattern file"));
        assert!(is_safe_command("find . -name '*.ts'"));
    }

    #[test]
    fn allows_git_read_commands() {
        assert!(is_safe_command("git status"));
        assert!(is_safe_command("git log --oneline"));
        assert!(is_safe_command("git diff"));
        assert!(is_safe_command("git branch"));
    }

    #[test]
    fn allows_package_manager_read_commands() {
        assert!(is_safe_command("npm list"));
        assert!(is_safe_command("npm outdated"));
        assert!(is_safe_command("yarn info react"));
    }

    #[test]
    fn allows_other_safe_commands() {
        assert!(is_safe_command("pwd"));
        assert!(is_safe_command("echo hello"));
        assert!(is_safe_command("wc -l file.txt"));
        assert!(is_safe_command("du -sh ."));
        assert!(is_safe_command("df -h"));
    }

    // ---- isSafeCommand: destructive commands ----
    #[test]
    fn blocks_file_modification_commands() {
        assert!(!is_safe_command("rm file.txt"));
        assert!(!is_safe_command("rm -rf dir"));
        assert!(!is_safe_command("mv old new"));
        assert!(!is_safe_command("cp src dst"));
        assert!(!is_safe_command("mkdir newdir"));
        assert!(!is_safe_command("touch newfile"));
    }

    #[test]
    fn blocks_git_write_commands() {
        assert!(!is_safe_command("git add ."));
        assert!(!is_safe_command("git commit -m 'msg'"));
        assert!(!is_safe_command("git push"));
        assert!(!is_safe_command("git checkout main"));
        assert!(!is_safe_command("git reset --hard"));
    }

    #[test]
    fn blocks_package_manager_installs() {
        assert!(!is_safe_command("npm install lodash"));
        assert!(!is_safe_command("yarn add react"));
        assert!(!is_safe_command("pip install requests"));
        assert!(!is_safe_command("brew install node"));
    }

    #[test]
    fn blocks_redirects() {
        assert!(!is_safe_command("echo hello > file.txt"));
        assert!(!is_safe_command("cat foo >> bar"));
        assert!(!is_safe_command(">file.txt"));
    }

    #[test]
    fn blocks_dangerous_commands() {
        assert!(!is_safe_command("sudo rm -rf /"));
        assert!(!is_safe_command("kill -9 1234"));
        assert!(!is_safe_command("reboot"));
    }

    #[test]
    fn blocks_editors() {
        assert!(!is_safe_command("vim file.txt"));
        assert!(!is_safe_command("nano file.txt"));
        assert!(!is_safe_command("code ."));
    }

    // ---- isSafeCommand: edge cases ----
    #[test]
    fn requires_command_to_be_in_safe_list() {
        assert!(!is_safe_command("unknown-command"));
        assert!(!is_safe_command("my-script.sh"));
    }

    #[test]
    fn handles_commands_with_leading_whitespace() {
        assert!(is_safe_command("  ls -la"));
        assert!(!is_safe_command("  rm file"));
    }

    // ---- cleanStepText (the original's six vitest cases, 1:1) ----
    #[test]
    fn clean_removes_markdown_bold_italic() {
        assert_eq!(clean_step_text("**bold text**"), "Bold text");
        assert_eq!(clean_step_text("*italic text*"), "Italic text");
    }

    #[test]
    fn clean_removes_markdown_code() {
        assert_eq!(clean_step_text("run `npm install`"), "Npm install");
        assert_eq!(
            clean_step_text("check the `config.json` file"),
            "Config.json file"
        );
    }

    #[test]
    fn clean_removes_leading_action_words() {
        assert_eq!(clean_step_text("Create the new file"), "New file");
        assert_eq!(clean_step_text("Run the tests"), "Tests");
        assert_eq!(clean_step_text("Check the status"), "Status");
    }

    #[test]
    fn clean_capitalizes_first_letter() {
        assert_eq!(clean_step_text("update config"), "Config");
    }

    #[test]
    fn clean_keeps_full_text() {
        let long = "This is a very long step description that exceeds the maximum allowed length for display";
        assert_eq!(clean_step_text(long), long);
    }

    #[test]
    fn clean_normalizes_whitespace() {
        assert_eq!(
            clean_step_text("multiple   spaces   here"),
            "Multiple spaces here"
        );
    }

    // ---- extractTodoItems ----
    #[test]
    fn extracts_numbered_items_after_plan_header() {
        let message = "Here's what we'll do:\n\nPlan:\n1. First step here\n2. Second step here\n3. Third step here";
        let items = extract_todo_items(message);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].step, 1);
        assert_eq!(items[0].text, "First step here");
        assert!(!items[0].completed);
    }

    #[test]
    fn extract_handles_bold_plan_header() {
        let items = extract_todo_items("**Plan:**\n1. Do something");
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn extract_handles_parenthesis_numbering() {
        let items = extract_todo_items("Plan:\n1) First item\n2) Second item");
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn extract_empty_without_plan_header() {
        let items = extract_todo_items("Here are some steps:\n1. First step\n2. Second step");
        assert!(items.is_empty());
    }

    #[test]
    fn extract_filters_short_items() {
        let items = extract_todo_items("Plan:\n1. OK\n2. This is a proper step");
        assert_eq!(items.len(), 1);
        assert!(items[0].text.contains("proper"));
    }

    #[test]
    fn extract_keeps_backtick_steps() {
        let items = extract_todo_items("Plan:\n1. `npm install`\n2. Run the build process");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "Npm install");
    }

    #[test]
    fn extract_last_plan_section_wins() {
        let message = "Some reasoning...\nPlan:\n1. Draft one\n2. Draft two\nNow the answer.\nPlan:\n1. Print 1\n2. Print 2\n3. Print 3";
        let items = extract_todo_items(message);
        assert_eq!(items.len(), 3);
        assert_eq!(
            items.iter().map(|i| i.text.clone()).collect::<Vec<_>>(),
            vec!["Print 1", "Print 2", "Print 3"]
        );
    }

    #[test]
    fn extract_markdown_step_titles() {
        let message =
            "Plan:\n1. **Explore** the repo structure\n2. `index.ts` — fix getTextContent";
        let items = extract_todo_items(message);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "Explore the repo structure");
        assert_eq!(items[1].text, "Index.ts — fix getTextContent");
    }

    // ---- extractDoneSteps (the original's eight vitest cases, 1:1) ----
    #[test]
    fn done_single_marker() {
        assert_eq!(
            extract_done_steps("I've completed the first step [DONE:1]"),
            vec![1]
        );
    }

    #[test]
    fn done_multiple_markers() {
        assert_eq!(
            extract_done_steps("Did steps [DONE:1] and [DONE:2] and [DONE:3]"),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn done_case_insensitive() {
        assert_eq!(
            extract_done_steps("[done:1] [DONE:2] [Done:3]"),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn done_marker_variants() {
        assert_eq!(
            extract_done_steps("[DONE:1] [DONE: 2] [DONE3] [Done:4] Done: 5"),
            vec![1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn done_prose_phrasings() {
        assert_eq!(
            extract_done_steps("Step 6 done, Step 7 is complete, Step 8 finished"),
            vec![6, 7, 8]
        );
    }

    #[test]
    fn done_negated_and_unfinished_ignored() {
        assert_eq!(
            extract_done_steps("Step 9 is not done, Step 10 incomplete"),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn done_collapses_duplicates() {
        assert_eq!(extract_done_steps("[DONE:1] [DONE: 1]"), vec![1]);
    }

    #[test]
    fn done_ignores_malformed_markers() {
        assert_eq!(extract_done_steps("[DONE:abc] [DONE:] [DONE:1]"), vec![1]);
    }

    // ---- markCompletedSteps / allStepsComplete ----
    #[test]
    fn mark_completes_matching_items() {
        let mut items = vec![
            TodoItem {
                step: 1,
                text: "First".into(),
                completed: false,
            },
            TodoItem {
                step: 2,
                text: "Second".into(),
                completed: false,
            },
            TodoItem {
                step: 3,
                text: "Third".into(),
                completed: false,
            },
        ];
        assert_eq!(mark_completed_steps("[DONE:1] [DONE:3]", &mut items), 2);
        assert!(items[0].completed);
        assert!(!items[1].completed);
        assert!(items[2].completed);
    }

    #[test]
    fn mark_returns_count_of_completed_items() {
        let mut items = vec![TodoItem {
            step: 1,
            text: "First".into(),
            completed: false,
        }];
        assert_eq!(mark_completed_steps("[DONE:1]", &mut items), 1);
        assert_eq!(mark_completed_steps("no markers", &mut items), 0);
    }

    #[test]
    fn mark_ignores_nonexistent_steps() {
        let mut items = vec![TodoItem {
            step: 1,
            text: "First".into(),
            completed: false,
        }];
        // Counts only newly marked items.
        assert_eq!(mark_completed_steps("[DONE:99]", &mut items), 0);
        assert!(!items[0].completed);
    }

    #[test]
    fn mark_no_double_complete() {
        let mut items = vec![TodoItem {
            step: 1,
            text: "First".into(),
            completed: true,
        }];
        mark_completed_steps("[DONE:1]", &mut items);
        assert!(items[0].completed);
    }

    #[test]
    fn all_steps_complete_phrasings() {
        assert!(all_steps_complete("All steps complete, wrapping up"));
        assert!(all_steps_complete("Every step is finished"));
        assert!(all_steps_complete("The plan is done"));
        assert!(!all_steps_complete("Step 1 complete, moving on"));
    }
}
