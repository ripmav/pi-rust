//! The `prompt-customizer` core extension (WP-1214, ADR 0005): the
//! fourth port of the six bridge-matrix examples — the upstream
//! `packages/coding-agent/examples/extensions/prompt-customizer.ts`,
//! byte-parity on its observable surface. It is the
//! **`systemPromptOptions.sections` reference port**: the first of
//! the E1S4 ports to read the core's `BuildSystemPromptOptions`
//! snapshot and write a prompt section.
//!
//! - Subscribes `before_agent_start` only (the original's single
//!   `pi.on`); registers no tools.
//! - **The read** (every turn): the original's
//!   `event.systemPromptOptions` — the port's
//!   `event.system_prompt_options`, filled from the command's
//!   top-level `systemPromptOptions` field by the shared dispatch core
//!   (WP-1214: the core builds it FRESH each run from the current
//!   tool set + discovered skills, so the snapshot reflects the
//!   CURRENT active tools — including any core-ext `set_active_tools`
//!   override, which is REAL since WP-1216 (the core filters the
//!   model's tool declarations by the set) — a change is picked up by
//!   the fresh-snapshot design with no port change). The original
//!   re-computes from the FRESH
//!   options on every `before_agent_start` — the port does too (no
//!   session cache; the handler is stateless).
//! - **The guidance** (the original's EXACT `buildToolGuidance`): the
//!   tool→line map, in order — `read` →
//!   `- Use `read` for file contents; it supports text and images.` +
//!   `- For large files, use `offset` and `limit` to read in
//!   chunks.`; `bash` → `- Use `bash` for file operations such as
//!   `ls`, `find`, and `grep`.`; `edit` → `- Use `edit` for precise
//!   text replacements that match existing content exactly.`;
//!   `write` → `- Use `write` to create new files or replace existing
//!   files completely.`; then, when `skills` is non-empty,
//!   `- Available skills: <skill.name, …>`. The lines join with
//!   newlines; the selection is `selectedTools.includes(name)`
//!   (`selectedTools` absent → nothing applies for tools).
//! - **The set/delete** (the original's EXACT section semantics):
//!   guidance non-empty → SET `sections.tool_guidance` to the joined
//!   lines (overwriting any existing value — the original assigns, it
//!   never merges); guidance empty → DELETE the key (a `null` value on
//!   the wire — the original's `delete
//!   options.sections.tool_guidance`). The Rust handler cannot mutate
//!   the borrowed event, so the change crosses as
//!   `BeforeAgentStartResult::sections` (the 1:1 map of the in-place
//!   mutation); the core applies it to the run's options and renders
//!   the set sections into the system prompt.
//!
//! Documented divergences (unreachable by any core fixture — they need
//! a skill object without a string `name`): the original joins
//! `skill.name` for every skill (a missing name renders as an empty
//! slot: `alpha, , beta`); the port drops non-string names
//! (`alpha, beta`). The core's skills always carry a `name`.
//!
//! The entry is the ABI symbol `pi_ext_core_init_v2` (see
//! `docs/core-extension-abi.md`).

use pi_ext::core::{PiCoreApi, PI_EXT_CORE_API_VERSION};
use pi_ext::pi::{
    BeforeAgentStartEvent, BeforeAgentStartResult, Extension, ExtensionContext, Pi,
    SystemPromptOptions,
};
use serde_json::Value;
use std::collections::BTreeMap;

/// The guidance builder (the original's `buildToolGuidance`, byte for
/// byte — the tool→line map, the order, the backticks, the join).
fn build_tool_guidance(options: Option<&SystemPromptOptions>) -> String {
    // The original: `options.selectedTools?.includes(name) ?? false`.
    let selected = options.and_then(|o| o.selected_tools.as_deref());
    let has_tool = |name: &str| selected.is_some_and(|t| t.iter().any(|x| x == name));
    let mut rules: Vec<String> = Vec::new();
    if has_tool("read") {
        rules.push("- Use `read` for file contents; it supports text and images.".to_string());
        rules.push("- For large files, use `offset` and `limit` to read in chunks.".to_string());
    }
    if has_tool("bash") {
        rules
            .push("- Use `bash` for file operations such as `ls`, `find`, and `grep`.".to_string());
    }
    if has_tool("edit") {
        rules.push(
            "- Use `edit` for precise text replacements that match existing content exactly."
                .to_string(),
        );
    }
    if has_tool("write") {
        rules.push(
            "- Use `write` to create new files or replace existing files completely.".to_string(),
        );
    }
    // The original: `options.skills && options.skills.length > 0` →
    // `- Available skills: ${skills.map((s) => s.name).join(", ")}.`
    if let Some(skills) = options
        .and_then(|o| o.skills.as_ref())
        .and_then(Value::as_array)
    {
        if !skills.is_empty() {
            let names: Vec<&str> = skills
                .iter()
                .filter_map(|s| s.get("name").and_then(Value::as_str))
                .collect();
            rules.push(format!("- Available skills: {}.", names.join(", ")));
        }
    }
    rules.join("\n")
}

/// The extension: stateless (the original's handler is a pure function
/// of `event.systemPromptOptions` — there is no session state to
/// carry, which is exactly the point of reading the fresh options
/// every turn).
struct PromptCustomizer;

impl Extension for PromptCustomizer {
    fn events(&self) -> Vec<&'static str> {
        vec!["before_agent_start"]
    }

    fn on_before_agent_start(
        &self,
        _pi: &Pi,

        event: &BeforeAgentStartEvent,
        _ctx: &ExtensionContext,
    ) -> Option<BeforeAgentStartResult> {
        // The original: re-compute from the FRESH options every turn,
        // then set or delete `sections.tool_guidance` (it always
        // returns a section change — set when the guidance is
        // non-empty, delete otherwise).
        let guidance = build_tool_guidance(event.system_prompt_options.as_ref());
        let mut sections = BTreeMap::new();
        sections.insert(
            "tool_guidance".to_string(),
            if guidance.is_empty() {
                None // the original's `delete options.sections.tool_guidance`
            } else {
                Some(guidance) // the original's `= guidance` (overwrite)
            },
        );
        Some(BeforeAgentStartResult {
            messages: None,
            system_prompt: None,
            sections: Some(sections),
        })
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
    pi_ext::core::init(api, PromptCustomizer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A `pi` for the direct handler calls (the `NullTransport` no-op
    /// stand-in — the handlers under test take no `pi` action).
    fn test_pi() -> Pi {
        Pi::new(
            ExtensionContext::default(),
            Box::new(pi_ext::pi::NullTransport),
        )
    }

    /// One event with the given options (the wire shape the core
    /// sends: `selectedTools` + `skills` under the top-level
    /// `systemPromptOptions`).
    fn event(options: Option<SystemPromptOptions>) -> BeforeAgentStartEvent {
        BeforeAgentStartEvent {
            kind: "before_agent_start".into(),
            message_type: Some("user".into()),
            prompt: Some("hi".into()),
            images: None,
            message: None,
            system_prompt: Some("BASE".into()),
            system_prompt_options: options,
        }
    }

    fn options(selected_tools: Option<Vec<&str>>, skills: Option<Value>) -> SystemPromptOptions {
        SystemPromptOptions {
            cwd: Some("/tmp".into()),
            selected_tools: selected_tools.map(|t| t.into_iter().map(str::to_string).collect()),
            skills,
            sections: Some(BTreeMap::new()),
            force_system_prompt: None,
        }
    }

    fn result_sections(event: &BeforeAgentStartEvent) -> BTreeMap<String, Option<String>> {
        PromptCustomizer
            .on_before_agent_start(&test_pi(), event, &test_ctx())
            .expect("always answers a section change")
            .sections
            .expect("always carries the section change")
    }

    /// The headless context (`NullUi` no-UI default).
    fn test_ctx() -> ExtensionContext {
        ExtensionContext {
            mode: "print".to_string(),
            cwd: "/tmp".to_string(),
            ..Default::default()
        }
    }

    /// The FULL guidance (all four built-ins + two skills): the
    /// original's EXACT lines, in the original's order, backticks and
    /// all.
    #[test]
    fn full_tool_and_skill_guidance_is_byte_exact() {
        let e = event(Some(options(
            Some(vec!["read", "bash", "edit", "write"]),
            Some(json_skills(&["alpha", "beta"])),
        )));
        let sections = result_sections(&e);
        assert_eq!(
            sections,
            BTreeMap::from([(
                "tool_guidance".to_string(),
                Some(
                    "- Use `read` for file contents; it supports text and images.\n\
                     - For large files, use `offset` and `limit` to read in chunks.\n\
                     - Use `bash` for file operations such as `ls`, `find`, and `grep`.\n\
                     - Use `edit` for precise text replacements that match existing content exactly.\n\
                     - Use `write` to create new files or replace existing files completely.\n\
                     - Available skills: alpha, beta."
                        .to_string()
                )
            )])
        );
    }

    /// Tool order follows the original's if-chain (read, bash, edit,
    /// write) regardless of the selection order; a partial selection
    /// yields only that tool's lines.
    #[test]
    fn partial_selection_yields_only_its_lines_in_original_order() {
        // Out of original order: only `write` and `read` apply.
        let e = event(Some(options(Some(vec!["write", "read"]), None)));
        let sections = result_sections(&e);
        assert_eq!(
            sections.get("tool_guidance"),
            Some(&Some(
                "- Use `read` for file contents; it supports text and images.\n\
                 - For large files, use `offset` and `limit` to read in chunks.\n\
                 - Use `write` to create new files or replace existing files completely."
                    .to_string()
            ))
        );
        // A single tool: its lines alone.
        let e = event(Some(options(Some(vec!["bash"]), None)));
        let sections = result_sections(&e);
        assert_eq!(
            sections.get("tool_guidance"),
            Some(&Some(
                "- Use `bash` for file operations such as `ls`, `find`, and `grep`.".to_string()
            ))
        );
    }

    /// Skills without any of the four tools: only the skills line.
    #[test]
    fn skills_line_alone() {
        let e = event(Some(options(Some(vec![]), Some(json_skills(&["solo"])))));
        let sections = result_sections(&e);
        assert_eq!(
            sections.get("tool_guidance"),
            Some(&Some("- Available skills: solo.".to_string()))
        );
    }

    /// The DELETE (the original's `delete options.sections.tool_guidance`):
    /// nothing applies (no matching tools, no skills — including absent
    /// `selectedTools`/`skills`) → `tool_guidance: null`.
    #[test]
    fn nothing_applies_deletes_the_section() {
        for opts in [
            options(Some(vec![]), None),
            options(None, None),
            options(Some(vec!["grep"]), Some(json!([]))),
            options(None, Some(json!([]))),
        ] {
            let e = event(Some(opts));
            let sections = result_sections(&e);
            assert_eq!(
                sections,
                BTreeMap::from([("tool_guidance".to_string(), None)]),
                "nothing applies must DELETE the section"
            );
        }
        // No options object at all (a command without the field):
        // nothing applies → delete.
        let e = event(None);
        let sections = result_sections(&e);
        assert_eq!(
            sections,
            BTreeMap::from([("tool_guidance".to_string(), None)])
        );
    }

    /// The per-turn freshness (the original re-computes from the FRESH
    /// options on every `before_agent_start` — no session cache): the
    /// SAME extension instance answers differently for different
    /// options, in either order (the stateless read follows the fresh
    /// options — nothing latches).
    #[test]
    fn the_handler_reads_fresh_options_every_call() {
        let ext = PromptCustomizer;
        let with = event(Some(options(Some(vec!["read"]), Some(json_skills(&["a"])))));
        let without = event(Some(options(None, None)));
        let ctx = test_ctx();
        let first = ext.on_before_agent_start(&test_pi(), &with, &ctx).unwrap();
        assert_eq!(
            first
                .sections
                .unwrap()
                .get("tool_guidance")
                .unwrap()
                .as_ref()
                .unwrap(),
            "- Use `read` for file contents; it supports text and images.\n\
             - For large files, use `offset` and `limit` to read in chunks.\n\
             - Available skills: a."
        );
        // The very next turn, new options: the guidance follows.
        let second = ext
            .on_before_agent_start(&test_pi(), &without, &ctx)
            .unwrap();
        assert_eq!(second.sections.unwrap().get("tool_guidance"), Some(&None));
        // …and back (no latching in either direction).
        let third = ext.on_before_agent_start(&test_pi(), &with, &ctx).unwrap();
        assert!(third
            .sections
            .unwrap()
            .get("tool_guidance")
            .unwrap()
            .is_some());
    }

    /// A non-string `name` is dropped (documented divergence — the
    /// original would render an empty slot; the core's skills always
    /// carry a string name).
    #[test]
    fn skills_without_a_string_name_are_dropped() {
        let e = event(Some(options(
            None,
            Some(json!([{"name": "ok"}, {"name": 42}, {}])),
        )));
        let sections = result_sections(&e);
        assert_eq!(
            sections.get("tool_guidance"),
            Some(&Some("- Available skills: ok.".to_string()))
        );
    }

    fn json_skills(names: &[&str]) -> Value {
        json!(names.iter().map(|n| json!({"name": n})).collect::<Vec<_>>())
    }
}
