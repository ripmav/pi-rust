//! The `permission-gate` core extension (WP-1212, ADR 0005): the second
//! port of the six bridge-matrix examples — the upstream
//! `packages/coding-agent/examples/extensions/permission-gate.ts`,
//! byte-parity on its observable surface. It is the
//! **blocking-decision + UI-dialog reference port**: the next ports
//! (WP-1213–1216) copy its decision-handler + dialog pattern.
//!
//! - Subscribes `tool_call` and inspects **`bash` tool calls only**
//!   (upstream: `if (event.toolName !== "bash") return undefined;`) — a
//!   decision on any other tool is a pass-through, never a block.
//! - The dangerous patterns are the original's EXACT regexes,
//!   case-insensitive, matched against the `command` parameter string:
//!   `/\brm\s+(-rf?|--recursive)/i`, `/\bsudo\b/i`,
//!   `/\b(chmod|chown)\b.*777/i` — the [patterns] module is a
//!   hand-rolled port of those three (no `regex` dependency — the
//!   pattern set is fixed; JS `\b`/`\s`/`.` semantics are replicated
//!   per character, incl. `.` not crossing line terminators).
//! - **Headless** (`ctx.has_ui` false): block with the original's exact
//!   reason `Dangerous command blocked (no UI for confirmation)`.
//! - **UI attached**: the original's exact `ui.select` prompt
//!   (`⚠️ Dangerous command:\n\n  <command>\n\nAllow?`) with options
//!   `["Yes", "No"]`; `Yes` → no decision (the tool proceeds), anything
//!   else — `No`, a dismissed/cancelled dialog, the host's timeout
//!   default — → block with the original's `Blocked by user`.
//! - Decision payload: the wire `tool_call` result —
//!   `{"block": true, "reason": "…"}` when blocking, `null` otherwise
//!   (`input` is never mutated, so the dispatch echoes it unchanged;
//!   the bridge contract in `docs/bridge-protocol.md`). The core records
//!   a blocked call as the toolResult `Blocked by extension: <reason>`
//!   and does not execute the tool.
//!
//! The entry is the ABI symbol `pi_ext_core_init_v1` (see
//! `docs/core-extension-abi.md`).

use pi_ext::core::{PiCoreApi, PI_EXT_CORE_API_VERSION};
use pi_ext::pi::{
    Extension, ExtensionContext, Pi, ToolCallEvent, ToolCallEventResult, UiDialogOptions,
};
use serde_json::Value;
use std::future::Future;

mod patterns;

struct PermissionGate;

impl Extension for PermissionGate {
    fn events(&self) -> Vec<&'static str> {
        vec!["tool_call"]
    }

    fn on_tool_call(
        &self,
        _pi: &Pi,

        event: &ToolCallEvent,
        ctx: &ExtensionContext,
    ) -> Option<ToolCallEventResult> {
        // Upstream scoping: the `bash` tool only, its `command`
        // parameter. A non-bash tool — or a bash call whose `command`
        // is not a string (the tool's schema enforces the string; the
        // original's JS `p.test(command)` would coerce it to
        // "undefined", which matches no pattern) — is a pass-through.
        let command = (event.tool_name == "bash")
            .then(|| event.input.get("command").and_then(Value::as_str))
            .flatten()?;

        if !patterns::is_dangerous(command) {
            return None;
        }

        if !ctx.has_ui {
            // In non-interactive mode, block by default (upstream
            // comment, the headless-safe default).
            return Some(block("Dangerous command blocked (no UI for confirmation)"));
        }

        // The original's prompt, byte for byte (⚠ = U+26A0 + U+FE0F
        // variation selector).
        let prompt = format!("\u{26A0}\u{FE0F} Dangerous command:\n\n  {command}\n\nAllow?");
        let options = vec!["Yes".to_string(), "No".to_string()];
        let choice = drive(
            ctx.ui
                .select(&prompt, &options, &UiDialogOptions::default()),
        );

        // Upstream: `if (choice !== "Yes")` → block (a `No`, a
        // dismissed dialog or the host's no-answer default all land
        // here).
        if choice.as_deref() != Some("Yes") {
            return Some(block("Blocked by user"));
        }
        None
    }
}

fn block(reason: &str) -> ToolCallEventResult {
    ToolCallEventResult {
        block: Some(true),
        reason: Some(reason.to_string()),
        terminate: None,
    }
}

/// Drive a dialog future to completion from a **synchronous** decision
/// handler (`on_tool_call` is sync in the v6 catalog — there is no
/// `await` at the handler boundary). The core target's dialog futures
/// complete in a SINGLE poll: their only step is the host's
/// `ui_request` vtable call, which blocks the calling thread until the
/// TUI answers or the host timeout applies (the HOST is the side that
/// blocks — the ABI's threading contract), so polling by hand is
/// exactly the blocking call a handler needs. `Pending` (a deferring
/// host — none in v1) resolves to the no-answer default, which the
/// caller maps to the same outcome as a dismissed dialog.
fn drive<F>(fut: F) -> F::Output
where
    F: Future + Unpin,
    F::Output: Default,
{
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    let mut fut = std::pin::pin!(fut);
    match std::future::Future::poll(fut.as_mut(), &mut cx) {
        std::task::Poll::Ready(out) => out,
        std::task::Poll::Pending => Default::default(),
    }
}

/// The ABI entry (v1).
///
/// # Safety
/// The host must pass a NULL or valid `PiCoreApi` it keeps valid for the
/// init call (the `pi_ext::core::init` contract).
#[no_mangle]
pub unsafe extern "C" fn pi_ext_core_init_v1(api: *const PiCoreApi) -> i32 {
    debug_assert_eq!(PI_EXT_CORE_API_VERSION, 1);
    // SAFETY: the caller's contract (see the `# Safety` section).
    pi_ext::core::init(api, PermissionGate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;

    /// A `pi` for the direct handler calls (the `NullTransport` no-op
    /// stand-in — the handlers under test take no `pi` action).
    fn test_pi() -> Pi {
        Pi::new(
            ExtensionContext::default(),
            Box::new(pi_ext::pi::NullTransport),
        )
    }

    /// The pattern parity matrix: the original's three regexes
    /// (case-insensitive JS) against the port's matchers. `true` =
    /// dangerous (upstream blocks / asks).
    #[test]
    fn patterns_match_the_original_regexes() {
        let cases: &[(&str, bool)] = &[
            // --- /\brm\s+(-rf?|--recursive)/i ---
            ("rm -rf /", true),
            ("rm -r dir", true),
            ("rm -rf", true),
            ("rm --recursive dir", true),
            ("rm  -rf  /", true),
            ("rm\t-rf\t/", true),
            ("rm\n-rf /", true), // JS `\s` includes the newline
            ("RM -RF /", true),
            ("Rm -Rf /", true),
            ("sudo rm -rf x", true), // the boundary is the space
            ("rm -rfx /", true),     // `rm -rf` inside a longer flag
            ("rm -f file", false),   // `-f` alone is NOT `-rf?`
            ("rm -fr x", false),     // the flag order matters (parity)
            ("rm file", false),
            ("rm -ri x", true), // `-rf?`: the `f` is OPTIONAL, so the `-r` prefix matches
            ("srm -rf /", false), // no word boundary before `rm`
            ("arm -rf /", false),
            ("rmx -rf /", false), // `rm` is followed by a word char, not `\s`
            // --- /\bsudo\b/i ---
            ("sudo true", true),
            ("sudo", true),
            ("SUDO x", true),
            ("sudo -u other cmd", true),
            ("echo sudo", true), // unanchored: the word appears
            ("insudo", false),
            ("sudoer", false), // no boundary after
            ("sudo x", true),
            // --- /\b(chmod|chown)\b.*777/i ---
            ("chmod 777 file", true),
            ("chown 777 file", true),
            ("CHMOD 777 file", true),
            ("chmod u+rwx 777", true),
            ("chmod 1777 file", true), // `777` as a substring
            ("chown 666 777", true),
            ("chmod 666\n777", false), // `.` does not cross the line terminator
            ("chmod 644 file", false),
            ("chmodx 777", false), // no word boundary after `chmod`
            ("schmod 777", false),
            ("echo 777", false), // no chmod/chown at all
            ("chmod 777", true), // `777` right at the end
        ];
        for (cmd, expected) in cases {
            assert_eq!(
                patterns::is_dangerous(cmd),
                *expected,
                "pattern parity for {cmd:?}"
            );
        }
    }

    /// The decision surface, host-free (a recording `ExtensionUI`): the
    /// pass-through scoping, the headless default and the dialog
    /// mapping, with the original's exact strings.
    struct RecUi {
        select_calls: std::sync::Mutex<Vec<(String, Vec<String>)>>,
        answer: Option<String>,
    }

    impl RecUi {
        fn new(answer: Option<String>) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                select_calls: std::sync::Mutex::new(Vec::new()),
                answer,
            })
        }
    }

    impl pi_ext::pi::ExtensionUI for RecUi {
        fn select(
            &self,
            title: &str,
            options: &[String],
            _opts: &UiDialogOptions,
        ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
            self.select_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((title.to_string(), options.to_vec()));
            let answer = self.answer.clone();
            Box::pin(async move { answer })
        }
        fn confirm(
            &self,
            _title: &str,
            _message: &str,
            _opts: &UiDialogOptions,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
            Box::pin(async { false })
        }
        fn input(
            &self,
            _title: &str,
            _placeholder: Option<&str>,
            _opts: &UiDialogOptions,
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
        fn notify(&self, _message: &str, _kind: Option<pi_ext::pi::NotifyKind>) {}
        fn custom(
            &self,
            _factory: pi_ext::pi::PaneFactory,
            _blocked: Option<pi_ext::wire::PaneBlocked>,
        ) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + '_>> {
            Box::pin(async { None })
        }
        fn set_status(&self, _key: &str, _text: Option<&str>) {}
        fn set_title(&self, _title: &str) {}
        fn set_editor_text(&self, _text: &str) {}
    }

    fn ctx_with(ui: std::sync::Arc<RecUi>, has_ui: bool) -> ExtensionContext {
        ExtensionContext {
            mode: if has_ui { "tui" } else { "print" }.to_string(),
            has_ui,
            cwd: "/tmp".to_string(),
            session_name: None,
            model: None,
            thinking_level: None,
            ui,
        }
    }

    fn tool_call(tool_name: &str, command: &str) -> ToolCallEvent {
        ToolCallEvent {
            kind: "tool_call".into(),
            tool_call_id: "tc_1".into(),
            parent_tool_call_id: None,
            tool_name: tool_name.into(),
            input: serde_json::json!({ "command": command }),
        }
    }

    #[test]
    fn headless_dangerous_bash_blocks_with_the_original_reason() {
        let ui = RecUi::new(Some("Yes".into()));
        let ctx = ctx_with(ui.clone(), false);
        let ext = PermissionGate;
        let r = ext
            .on_tool_call(&test_pi(), &tool_call("bash", "sudo true"), &ctx)
            .expect("dangerous bash must decide");
        assert_eq!(r.block, Some(true));
        assert_eq!(
            r.reason.as_deref(),
            Some("Dangerous command blocked (no UI for confirmation)")
        );
        // Headless: the dialog is never even shown (upstream checks
        // `ctx.hasUI` before `ui.select`).
        assert!(ui.select_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn dialog_yes_proceeds_and_no_or_cancel_block_with_the_original_reason() {
        let ext = PermissionGate;
        let command = "rm -rf /";

        // `Yes` → no decision (the tool proceeds).
        let ui = RecUi::new(Some("Yes".into()));
        let ctx = ctx_with(ui.clone(), true);
        assert_eq!(
            ext.on_tool_call(&test_pi(), &tool_call("bash", command), &ctx),
            None
        );

        // `No` → `Blocked by user`.
        let ui = RecUi::new(Some("No".into()));
        let ctx = ctx_with(ui.clone(), true);
        let r = ext
            .on_tool_call(&test_pi(), &tool_call("bash", command), &ctx)
            .expect("`No` must block");
        assert_eq!(r.block, Some(true));
        assert_eq!(r.reason.as_deref(), Some("Blocked by user"));

        // Cancelled / no answer (`None`) → `Blocked by user`
        // (upstream: `choice !== "Yes"`).
        let ui = RecUi::new(None);
        let ctx = ctx_with(ui.clone(), true);
        let r = ext
            .on_tool_call(&test_pi(), &tool_call("bash", command), &ctx)
            .expect("no answer must block");
        assert_eq!(r.block, Some(true));
        assert_eq!(r.reason.as_deref(), Some("Blocked by user"));
    }

    #[test]
    fn the_prompt_and_options_are_the_originals() {
        let ui = RecUi::new(Some("Yes".into()));
        let ctx = ctx_with(ui.clone(), true);
        let ext = PermissionGate;
        let _ = ext.on_tool_call(&test_pi(), &tool_call("bash", "sudo true"), &ctx);
        let calls = ui.select_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].0,
            "\u{26A0}\u{FE0F} Dangerous command:\n\n  sudo true\n\nAllow?"
        );
        assert_eq!(calls[0].1, vec!["Yes".to_string(), "No".to_string()]);
    }

    #[test]
    fn non_bash_tools_and_safe_bash_pass_through() {
        let ui = RecUi::new(Some("Yes".into()));
        let ctx = ctx_with(ui.clone(), true);
        let ext = PermissionGate;
        // A non-bash tool with a dangerous-looking input: no decision,
        // no dialog (upstream scoping).
        let write = ToolCallEvent {
            kind: "tool_call".into(),
            tool_call_id: "tc_2".into(),
            parent_tool_call_id: None,
            tool_name: "write".into(),
            input: serde_json::json!({ "command": "sudo true" }),
        };
        assert_eq!(ext.on_tool_call(&test_pi(), &write, &ctx), None);
        // Safe bash commands.
        for cmd in ["echo ok", "rm file", "ls -la", "chmod 644 x", ""] {
            assert_eq!(
                ext.on_tool_call(&test_pi(), &tool_call("bash", cmd), &ctx),
                None,
                "safe bash {cmd:?} must pass"
            );
        }
        assert!(ui.select_calls.lock().unwrap().is_empty());
    }
}
