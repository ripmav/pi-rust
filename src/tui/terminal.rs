//! WP-601: thin crossterm adapter around `TuiApp`. Raw mode + alt screen,
//! a blocking stdin reader thread (crossterm's blocking API) feeding the
//! async TUI loop, event-driven redraws.
//!
//! WP-604 additions: the `ui` channel carries dialog requests
//! (`extension_ui_request` select/confirm/input/editor) and `on_dialog`
//! reports each closed dialog (answered -> the caller sends the bridge
//! response; timed out -> no response, the sidecar resolved with its
//! upstream default).
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as TermEvent,
};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen, SetTitle};
use ratatui::backend::CrosstermBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Terminal;
use serde_json::{json, Value};
use tokio::sync::mpsc;

/// E5S10: the TUI backend — the crossterm backend over the [`LinkWriter`]
/// (OSC 8 hyperlink wrapping of the frame stream; transparent when the
/// terminal has no hyperlink support).
type TuiBackend = CrosstermBackend<super::termcaps::LinkWriter<std::io::Stdout>>;

/// Run the TUI loop until the app sets `exit`.
/// - `events`: core event broadcast (EventLog stream).
/// - `ui`: dialog requests from the core (WP-604).
/// - `on_submit`: called with the submitted input text.
/// - `on_dialog`: called when a dialog closes (WP-604).
/// - `agent_dir`: used by `/theme <name>` to load the named theme (WP-607);
///   an invalid theme is shown in the status bar, the old theme stays.
/// - `session_dir`: E5S21 — the settings `sessionDir` (the `/resume`
///   picker lists the default dir + this one).
/// - `on_request`: WP-608 slash commands that need the bridge; the closure
///   sends the request and renders the result via a TUI-only event.
/// - `on_resume`: WP-609 session resume — loads the file and swaps the
///   core's active session; the return carries the loaded session for the
///   TUI display reset.
/// - `on_exit`: called once when the user quits.
/// - `on_compact`: E5S5 slice 1 — `/compact [instructions]` sends the
///   `Item::Compact` to the core's agent loop (the outcome arrives as a
///   TUI `system` event).
// Ten wire/callback parameters: each maps to one TUI responsibility
// (events, ui, submit, dialog, theme dir, request, resume, exit, pane,
// compact) plus the E5S5 session-lifecycle bundle (`cmds`).
#[allow(clippy::too_many_arguments)]
pub async fn run<F, G, H, I, J, K, L>(
    app: &mut super::TuiApp,
    mut events: mpsc::UnboundedReceiver<Value>,
    mut ui: mpsc::UnboundedReceiver<Value>,
    mut on_submit: F,
    mut on_dialog: H,
    agent_dir: std::path::PathBuf,
    session_dir: Option<std::path::PathBuf>,
    mut on_request: I,
    mut on_resume: J,
    mut on_exit: G,
    mut on_pane_key: K,
    mut on_compact: L,
    mut cmds: super::SessionCmds,
) -> anyhow::Result<()>
where
    F: FnMut(&str) + Send,
    G: FnMut() + Send,
    H: FnMut(super::dialog::DialogOutcome) + Send,
    I: FnMut(String, Value, &str, Value) + Send,
    J: FnMut(&str) -> Result<(String, Option<String>, Vec<Value>), String> + Send,
    // WP-1006: a key for the open custom pane — fire-and-forget over the
    // bridge (the sidecar's component decides when the pane closes).
    K: FnMut(Value) + Send,
    // E5S5 slice 1: /compact — send the item to the core's agent loop.
    L: FnMut(Option<String>) + Send,
{
    // Stdin reader thread: crossterm's blocking poll+read into a channel.
    // The stop flag bounds the final join: without it the reader only
    // notices the dropped channel on the *next* key event (never comes on
    // quit), so the join would hang the whole shutdown.
    // E5S10: the pause flag stops the reader while the external editor
    // owns stdin (two readers on one tty race for the keys).
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<TermEvent>();
    let reader_stop = Arc::new(AtomicBool::new(false));
    let reader_stop_r = reader_stop.clone();
    let reader_pause = Arc::new(AtomicBool::new(false));
    let reader_pause_r = reader_pause.clone();
    let reader = std::thread::spawn(move || loop {
        if reader_stop_r.load(Ordering::Relaxed) {
            break;
        }
        if reader_pause_r.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        match event::poll(Duration::from_millis(50)) {
            Ok(true) => {
                if let Ok(ev) = event::read() {
                    if stdin_tx.send(ev).is_err() {
                        break;
                    }
                }
            }
            Ok(false) => {}
            Err(_) => break,
        }
    });

    // E5S10: the capability detection gates the OSC 8 wrapping (the image
    // emit gates on `app.caps` — the same detection, detected once more
    // for the app at construction).
    let caps = super::termcaps::detect();
    let mut backend = TuiBackend::new(super::termcaps::LinkWriter::new(
        std::io::stdout(),
        caps.hyperlinks,
    ));
    terminal::enable_raw_mode().context("enabling raw mode")?;
    // E5S10: mouse capture (wheel scroll + selection); terminals without
    // mouse support simply never send the events (the documented v0
    // degrade path — upstream enables it for the fullscreen TUI too).
    execute!(
        backend,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableMouseCapture
    )?;
    let mut term = Terminal::new(backend).context("init terminal")?;
    app.set_size(
        term.size()
            .map(|s| (s.width, s.height))
            .unwrap_or((80, 24))
            .0,
        term.size()
            .map(|s| (s.width, s.height))
            .unwrap_or((80, 24))
            .1,
    );

    // Redraws are event-driven (keys, core events, resizes, dialogs).
    let mut dirty = true;

    let result = (async {
        loop {
            // The pty/terminal size can change at any time (startup race,
            // user resize): re-read it before every draw.
            if let Err(e) = term.autoresize() {
                eprintln!("[tui] resize: {e}");
            }
            // E5S10: drain the app's escape-sequence queue (OSC 7501
            // program status, OSC 52 clipboard writes, kitty/iterm2 image
            // transmissions) onto the output stream, then flush so the
            // sequences land before the next frame's diff.
            if !app.outgoing.is_empty() {
                let seqs = std::mem::take(&mut app.outgoing);
                for s in &seqs {
                    let _ = std::io::Write::write_all(term.backend_mut(), s.as_bytes());
                }
                let _ = std::io::Write::flush(term.backend_mut());
            }
            // WP-604: a dialog whose sidecar-side timeout fired stops being
            // shown; the sidecar already resolved with its default, so no
            // bridge response goes out.
            if let Some(outcome) = app.take_expired_dialog(std::time::Instant::now()) {
                on_dialog(outcome);
                dirty = true;
            }
            if dirty {
                term.draw(|f| {
                    let area = f.area();
                    app.render_to(f.buffer_mut(), area);
                })?;
                dirty = false;
            }
            tokio::select! {
                ev = stdin_rx.recv() => match ev {
                    Some(e) => {
                        // WP-609: an open picker owns the keys.
                        if app.picker.is_some() {
                            if let Some(outcome) = app.handle_picker_key(&e) {
                                let kind = app.picker_kind;
                                app.picker = None;
                                match (kind, outcome) {
                                    (super::PickerKind::Model, super::picker::PickerOutcome::Selected { value, .. }) => {
                                        if let Some((provider, model)) = value.split_once('/') {
                                            on_request(
                                                format!("/model {value}"),
                                                json!({ "model": value }),
                                                "set_model_request",
                                                json!({ "provider": provider, "modelId": model }),
                                            );
                                        }
                                    }
                                    (super::PickerKind::Session, super::picker::PickerOutcome::Selected { value, .. }) => {
                                        match on_resume(&value) {
                                            Ok((id, name, msgs)) => {
                                                app.session = id;
                                                // E5S5 slice 2: the resumed
                                                // session's own name (or none)
                                                // replaces the old one in the
                                                // status bar.
                                                app.session_name = name;
                                                app.transcript =
                                                    transcript_from_msgs(&msgs);
                                                app.scroll = 0;
                                                // WP-706: upstream
                                                // resetExtensionUI on session
                                                // replacement — the chrome
                                                // belongs to the old session.
                                                app.clear_extension_chrome();
                                            }
                                            Err(e) => {
                                                crate::corelog::line(&format!("[core] resume: {e}"));
                                                app.last_error = Some(format!("resume: {e}"));
                                            }
                                        }
                                    }
                                    (super::PickerKind::Fork, super::picker::PickerOutcome::Selected { value, .. }) => {
                                        // E5S5 slice 2: the fork landed in a
                                        // sibling session; the forked message's
                                        // text re-arms the editor (upstream
                                        // selectedText) for the re-prompt.
                                        match (cmds.fork)(value.clone()) {
                                            Ok((id, text, msgs)) => {
                                                app.session = id;
                                                app.session_name = None;
                                                // The fork keeps the path
                                                // up to the fork point —
                                                // re-render it (empty for a
                                                // fork before the first
                                                // user message).
                                                app.transcript =
                                                    transcript_from_msgs(&msgs);
                                                app.scroll = 0;
                                                app.usage = super::UsageStats::default();
                                                app.clear_extension_chrome();
                                                app.input = text.clone();
                                                app.cursor = (
                                                    text.matches('\n').count(),
                                                    text.rsplit('\n')
                                                        .next()
                                                        .map(|l| l.chars().count())
                                                        .unwrap_or(0),
                                                );
                                                app.push_command_output("Forked to new session".into());
                                            }
                                            Err(e) => {
                                                crate::corelog::line(&format!("[core] /fork: {e}"));
                                                app.last_error = Some(format!("fork: {e}"));
                                            }
                                        }
                                    }
                                    (super::PickerKind::Tree, super::picker::PickerOutcome::Selected { value, display, .. }) => {
                                        // E5S5 slice 2: navigation — the leaf
                                        // moves to the entry (the next append
                                        // branches from it); the transcript
                                        // re-renders to the new path.
                                        // Selecting the current leaf is the
                                        // upstream no-op ("Already at this
                                        // point"; the row carries the `●`
                                        // marker).
                                        if display.starts_with("●") {
                                            app.push_command_output("Already at this point".into());
                                        } else {
                                            match (cmds.navigate)(value.clone()) {
                                                Ok((id, msgs)) => {
                                                    app.session = id;
                                                    app.transcript =
                                                        transcript_from_msgs(&msgs);
                                                    app.scroll = 0;
                                                    app.push_command_output("Navigated to selected point".into());
                                                }
                                                Err(e) => {
                                                    crate::corelog::line(&format!("[core] tree: {e}"));
                                                    app.last_error = Some(format!("navigate: {e}"));
                                                }
                                            }
                                        }
                                    }
                                    (super::PickerKind::Trust, super::picker::PickerOutcome::Selected { value, .. }) => {
                                        // WP-1102 (D6): persist the selection (no live
                                        // re-resolve — the decision applies on the
                                        // next start, per the status line).
                                        let options = crate::trust::trust_options(
                                            std::path::Path::new(&app.cwd),
                                            false,
                                        );
                                        let idx: usize = value.parse().unwrap_or(0);
                                        if let Some(opt) = options.get(idx) {
                                            let store = crate::trust::ProjectTrustStore::new(&agent_dir);
                                            match store.set_many(&opt.updates) {
                                                Ok(()) => app.push_command_output(format!(
                                                    "Saved trust decision: {}. Restart pi for this to take effect.",
                                                    if opt.trusted { "trusted" } else { "untrusted" }
                                                )),
                                                Err(e) => {
                                                    crate::corelog::line(&format!("[core] trust: {e}"));
                                                    app.last_error = Some(format!("trust: {e}"));
                                                }
                                            }
                                        }
                                    }
                                    (_, super::picker::PickerOutcome::Cancelled) => {}
                                }
                            }
                        } else if let Some(key) = app.handle_pane_key(&e) {
                            on_pane_key(key);
                        } else if let Some(outcome) = app.handle_dialog_key(&e) {
                            on_dialog(outcome);
                        } else if let Some(action) = app.handle_key(e) {
                            match action {
                                super::TuiAction::Submit(text) => on_submit(&text),
                                super::TuiAction::EditorClosed(outcome) => on_dialog(outcome),
                                super::TuiAction::SwitchTheme(name) => {
                                    // WP-607: in-place theme switch; an invalid
                                    // theme keeps the old one and reports.
                                    match super::theme::Theme::load(&agent_dir, &name) {
                                        Ok(t) => {
                                            app.theme = t;
                                            app.last_error = None;
                                        }
                                        Err(e) => {
                                            crate::corelog::line(&format!("[core] theme: {e}"));
                                            app.last_error = Some(format!("theme: {e}"));
                                        }
                                    }
                                }
                                super::TuiAction::BridgeShortcut { key } => {
                                    // WP-705: the sidecar resolves the key to the
                                    // registered handler; a handler error renders
                                    // through the same result event (upstream
                                    // showError equivalent).
                                    on_request(format!("shortcut {key}"), Value::Null, "shortcut", json!({ "key": key }));
                                }
                                                                super::TuiAction::BridgeCommand { name, args } => {
                                    on_request(format!("/{name}"), Value::Null, "command", json!({ "name": name, "args": args }));
                                }
                                super::TuiAction::SetThinking { level } => {
                                    on_request(format!("/thinking {level}"), Value::Null, "set_thinking_level_request", json!({ "level": level }));
                                }
                                super::TuiAction::SetModel { provider, model } => {
                                    on_request(
                                        format!("/model {provider}/{model}"),
                                        json!({ "model": format!("{provider}/{model}") }),
                                        "set_model_request",
                                        json!({ "provider": provider, "modelId": model }),
                                    );
                                }
                                // E5S5 slice 1: /compact — the core runs the
                                // on-demand compaction (the outcome is a TUI
                                // system line, no bridge round trip).
                                super::TuiAction::Compact(instructions) => {
                                    on_compact(instructions);
                                }
                                // E5S5 slice 2: /new — a sibling session file;
                                // the core identity + transcript reset in place
                                // (upstream "✓ New session started").
                                super::TuiAction::NewSession => match (cmds.new)() {
                                    Ok(id) => {
                                        app.session = id;
                                        app.session_name = None;
                                        app.transcript.clear();
                                        app.scroll = 0;
                                        // The core re-emits zeroed usage on
                                        // the event channel; the local reset
                                        // avoids the old session's bar for a frame.
                                        app.usage = super::UsageStats::default();
                                        app.clear_extension_chrome();
                                        app.push_command_output("✓ New session started".into());
                                    }
                                    Err(e) => {
                                        crate::corelog::line(&format!("[core] /new: {e}"));
                                        app.last_error = Some(format!("new session: {e}"));
                                    }
                                },
                                // E5S5 slice 2: /name — the transcript line comes
                                // back from the core (set / show current / usage).
                                super::TuiAction::SetName(args) => {
                                    let (line, name) = (cmds.name)(&args);
                                    app.session_name = name;
                                    if line.starts_with('✗') {
                                        app.last_error = Some(line);
                                    } else {
                                        app.push_command_output(line);
                                    }
                                }
                                // E5S5 slice 2: /clone — whole-copy sibling session
                                // at the current position (upstream status line).
                                super::TuiAction::CloneSession => match (cmds.clone)() {
                                    Ok((id, msgs)) => {
                                        app.session = id;
                                        app.transcript =
                                            transcript_from_msgs(&msgs);
                                        app.scroll = 0;
                                        app.usage = super::UsageStats::default();
                                        app.push_command_output("Cloned to new session".into());
                                    }
                                    Err(e) => {
                                        crate::corelog::line(&format!("[core] /clone: {e}"));
                                        app.last_error = Some(format!("clone: {e}"));
                                    }
                                }
                                // E5S5 slice 2: /fork — the user-message selector
                                // (upstream showUserMessageSelector).
                                super::TuiAction::ForkSession => {
                                    let rows = (cmds.fork_messages)();
                                    if rows.is_empty() {
                                        app.last_error =
                                            Some("no user messages to fork yet".into());
                                    } else {
                                        app.picker_kind = super::PickerKind::Fork;
                                        app.picker = Some(super::picker::Picker::new(
                                            "Fork from user message",
                                            rows
                                                .into_iter()
                                                .map(|(value, display)| {
                                                    super::picker::PickerItem {
                                                        display,
                                                        value,
                                                    }
                                                })
                                                .collect(),
                                        ));
                                    }
                                }
                                // E5S5 slice 2: /tree + double-Esc — the tree
                                // view (upstream TreeSelectorComponent; v0:
                                // selection navigates, no summarization/labels).
                                super::TuiAction::OpenTree => {
                                    if app.pending {
                                        // Upstream: navigation waits for the
                                        // response to finish.
                                        app.last_error = Some(
                                            "wait for the current response to finish before navigating the session tree".into(),
                                        );
                                    } else {
                                        let rows = (cmds.tree)();
                                        if rows.is_empty() {
                                            app.push_command_output("No entries in session".into());
                                        } else {
                                            app.picker_kind = super::PickerKind::Tree;
                                            app.picker = Some(super::picker::Picker::new(
                                                "Session tree (enter navigates)",
                                                rows
                                                    .into_iter()
                                                    .map(|(value, display)| {
                                                        super::picker::PickerItem {
                                                            display,
                                                            value,
                                                        }
                                                    })
                                                    .collect(),
                                            ));
                                        }
                                    }
                                }
                                // E5S5 slice 2: /session — the info + stats block.
                                super::TuiAction::SessionInfo => {
                                    app.push_command_output((cmds.session_info)());
                                }
                                // E5S9: /mcp — the MCP server status report.
                                super::TuiAction::McpStatus => {
                                    app.push_command_output((cmds.mcp_status)());
                                }
                                // E5S5 slice 3: /export — the upstream format
                                // rule lives in the closure (the .jsonl
                                // extension picks JSONL); the result line is
                                // the upstream `Session exported to:` status.
                                super::TuiAction::ExportSession(path) => {
                                    match (cmds.export)(path) {
                                        Ok(line) => app.push_command_output(line),
                                        Err(e) => {
                                            crate::corelog::line(&format!("[core] /export: {e}"));
                                            app.last_error = Some(format!("export: {e}"));
                                        }
                                    }
                                }
                                // E5S5 slice 3: /import — the active session
                                // swaps to the imported file (upstream
                                // importFromJsonl); the transcript re-renders
                                // to the imported session (the same reset as
                                // /resume — its name + the old chrome are
                                // replaced).
                                super::TuiAction::ImportSession(path) => {
                                    let imported = path.clone();
                                    match (cmds.import)(path) {
                                        Ok((id, name, msgs)) => {
                                            app.session = id;
                                            app.session_name = name;
                                            app.transcript =
                                                transcript_from_msgs(&msgs);
                                            app.scroll = 0;
                                            app.usage = super::UsageStats::default();
                                            app.clear_extension_chrome();
                                            app.push_command_output(format!(
                                                "Session imported from: {imported}"
                                            ));
                                        }
                                        Err(e) => {
                                            crate::corelog::line(&format!("[core] /import: {e}"));
                                            app.last_error = Some(format!("import: {e}"));
                                        }
                                    }
                                }
                                // E5S5 slice 3: /share — the local artifacts
                                // (upstream shareSession; the hosted upload
                                // is the documented v0 gap in the line).
                                super::TuiAction::ShareSession => {
                                    match (cmds.share)() {
                                        Ok(line) => app.push_command_output(line),
                                        Err(e) => {
                                            crate::corelog::line(&format!("[core] /share: {e}"));
                                            app.last_error = Some(format!("share: {e}"));
                                        }
                                    }
                                }
                                // E5S5 slice 3: /bug — the paste-ready report
                                // file in the cwd (upstream reportBug, the
                                // upload is the documented v0 gap in the line).
                                super::TuiAction::BugReport(hint) => {
                                    match (cmds.bug)(hint) {
                                        Ok(line) => app.push_command_output(line),
                                        Err(e) => {
                                            crate::corelog::line(&format!("[core] /bug: {e}"));
                                            app.last_error = Some(format!("bug report: {e}"));
                                        }
                                    }
                                }
                                super::TuiAction::OpenSessionsPicker => {
                                    // WP-609: the session list (shared with
                                    // --list-sessions) feeds the picker.
                                    // E5S21: default dir + settings sessionDir.
                                    let mut roots = vec![agent_dir.join("sessions")];
                                    if let Some(c) = &session_dir {
                                        roots.push(c.clone());
                                    }
                                    let infos = crate::session::list_roots(&roots);
                                    if infos.is_empty() {
                                        app.last_error =
                                            Some("no sessions to resume under the agent dir".into());
                                    } else {
                                        let items = infos
                                            .iter()
                                            .map(|s| {
                                                let label = s
                                                    .name
                                                    .clone()
                                                    .unwrap_or_else(|| format!("session {}", &s.id[..s.id.len().min(8)]));
                                                let display = format!("{label} \u{b7} {}", s.updated.as_deref().unwrap_or("-"));
                                                super::picker::PickerItem { display, value: s.path.to_string_lossy().to_string() }
                                            })
                                            .collect();
                                        app.picker_kind = super::PickerKind::Session;
                                        app.picker = Some(super::picker::Picker::new("Resume session", items));
                                    }
                                }
                                // WP-1102 (D6): the /trust selector (3 options, no
                                // session-only — upstream TrustSelectorComponent).
                                super::TuiAction::Trust => {
                                    app.picker_kind = super::PickerKind::Trust;
                                    let items = crate::trust::trust_options(
                                        std::path::Path::new(&app.cwd),
                                        false,
                                    )
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, o)| super::picker::PickerItem {
                                        display: o.label,
                                        value: i.to_string(),
                                    })
                                    .collect();
                                    app.picker = Some(super::picker::Picker::new(
                                        "Trust project folder?",
                                        items,
                                    ));
                                }
                                // E5S10: the external editor — release the
                                // terminal, run $VISUAL/$EDITOR on a temp
                                // file, the edited content replaces the
                                // input (upstream `editor.external`).
                                super::TuiAction::ExternalEditor(text) => {
                                    run_external_editor(
                                        &mut term, &reader_pause, &text, app,
                                    );
                                }
                                // E5S10: /reload — re-read keybindings,
                                // settings, skills, prompts and themes
                                // (upstream semantics).
                                super::TuiAction::Reload => match (cmds.reload)() {
                                    Ok(o) => {
                                        app.kb = o.kb;
                                        if let Some(t) = o.theme {
                                            app.theme = t;
                                            app.last_error = None;
                                        }
                                        if let Some(e) = o.theme_error {
                                            app.last_error =
                                                Some(format!("theme: {e}"));
                                        }
                                        if let Some(h) = o.hide_thinking {
                                            app.hide_thinking = h;
                                        }
                                        app.skills = o.skills;
                                        app.templates = o.templates;
                                        app.refresh_slash();
                                        app.push_command_output(o.summary);
                                    }
                                    Err(e) => {
                                        crate::corelog::line(&format!("[core] /reload: {e}"));
                                        app.last_error =
                                            Some(format!("reload: {e}"));
                                    }
                                },
                                // E5S10: a settings field changed in the
                                // menu — write the merge into settings.json
                                // and apply the live effects.
                                super::TuiAction::SaveSetting { field: _, path, value } => {
                                    match super::settings_menu::write_setting(
                                        &agent_dir, &path, value.clone(),
                                    ) {
                                        Ok(()) => {
                                            // Live effects (upstream: the
                                            // settings watcher applies them).
                                            if path.len() == 1 {
                                                match path[0].as_str() {
                                                    "theme" => {
                                                        if let Some(name) =
                                                            super::theme::resolve_theme_setting(
                                                                value.as_str(),
                                                            )
                                                        {
                                                            match super::theme::Theme::load(
                                                                &agent_dir, &name,
                                                            ) {
                                                                Ok(t) => {
                                                                    app.theme = t;
                                                                    app.last_error = None;
                                                                }
                                                                Err(e) => {
                                                                    app.last_error = Some(
                                                                        format!("theme: {e}"),
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }
                                                    "hideThinkingBlock" => {
                                                        if let Some(b) = value.as_bool() {
                                                            app.hide_thinking = b;
                                                        }
                                                    }
                                                    _ => {}
                                                }
                                            }
                                            let shown = match &value {
                                                Value::String(s) => s.clone(),
                                                other => other.to_string(),
                                            };
                                            app.push_command_output(format!(
                                                "Saved {} = {shown}",
                                                path.join(".")
                                            ));
                                        }
                                        Err(e) => {
                                            crate::corelog::line(&format!(
                                                "[core] settings: {e}"
                                            ));
                                            app.last_error =
                                                Some(format!("settings: {e}"));
                                        }
                                    }
                                }
                            }
                        }
                        dirty = true;
                        if app.exit {
                            on_exit();
                            break;
                        }
                    }
                    None => break,
                },
                // WP-604: dialog request from the core.
                req = ui.recv() => match req {
                    Some(v) => {
                        // WP-1006: custom-pane lifecycle (one-way from the
                        // sidecar; pane_close drops the pane).
                        match v.get("type").and_then(serde_json::Value::as_str) {
                            Some("pane_open") => {
                                if let Some(pane) = super::pane::Pane::from_open(&v) {
                                    app.pane = Some(pane);
                                    dirty = true;
                                }
                            }
                            Some("pane_update") => {
                                if let Some(pane) = app.pane.as_mut() {
                                    pane.apply_update(&v);
                                    dirty = true;
                                }
                            }
                            Some("pane_close") => {
                                if app
                                    .pane
                                    .as_ref()
                                    .is_some_and(|p| p.id == v.get("id").and_then(serde_json::Value::as_str).unwrap_or(""))
                                {
                                    app.pane = None;
                                    dirty = true;
                                }
                            }
                            _ => {
                                // WP-605: the `editor` dialog reuses the editor pane.
                                let opened = if v.get("method").and_then(serde_json::Value::as_str) == Some("editor") {
                                    app.open_editor_session(&v)
                                } else {
                                    app.open_dialog(&v)
                                };
                                if opened {
                                    dirty = true;
                                }
                            }
                        }
                    }
                    None => break,
                },
                ev = events.recv() => match ev {
                    // WP-603: drain the burst before drawing — a stream of
                    // token deltas becomes one render, not one per token.
                    // Lossless mpsc: no Lagged arm — a slow render queueing
                    // events can no longer drop them (CI macOS found it).
                    Some(first) => {
                        let mut v = first;
                        loop {
                            app.apply_event(&v);
                            // WP-706: the extension title also sets the
                            // terminal window/tab title (upstream setTitle
                            // is window-title-only; the status-bar segment
                            // comes from apply_event).
                            if v.get("kind").and_then(|k| k.as_str()) == Some("set_title") {
                                if let Some(t) = v.get("title").and_then(|n| n.as_str()) {
                                    let _ = execute!(term.backend_mut(), SetTitle(t));
                                }
                            }
                            // WP-607: theme switch from the core (pi.setTheme).
                            if v.get("kind").and_then(|k| k.as_str()) == Some("set_theme") {
                                if let Some(name) = v.get("name").and_then(|n| n.as_str()) {
                                    match super::theme::Theme::load(&agent_dir, name) {
                                        Ok(t) => {
                                            app.theme = t;
                                            app.last_error = None;
                                        }
                                        Err(e) => {
                                            crate::corelog::line(&format!("[core] theme: {e}"));
                                            app.last_error = Some(format!("theme: {e}"));
                                        }
                                    }
                                }
                            }
                            match events.try_recv() {
                                Ok(more) => v = more,
                                Err(_) => break,
                            }
                        }
                        dirty = true;
                    }
                    // The sender dropped: the run ended.
                    None => break,
                },
            }
        }
        Ok(())
    })
    .await;

    // Always restore the terminal, even on error. Stop the reader first so
    // the join returns within one poll interval instead of hanging.
    reader_stop.store(true, Ordering::Relaxed);
    let _ = term.show_cursor();
    execute!(
        term.backend_mut(),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    let _ = terminal::disable_raw_mode();
    let _ = reader.join();
    result
}

/// E5S10: the external-editor round trip (upstream `editor.external`,
/// Ctrl+G): release the terminal (alt screen + raw mode + the stdin
/// reader), run `$VISUAL`/`$EDITOR` on a temp file holding the editor's
/// text, and put the edited content back (BOM + one trailing newline
/// stripped — upstream). The editor failing leaves the text unchanged;
/// no editor configured is the upstream notice. Multi-line content
/// round-trips through the file (the PTY test drives a fake `$EDITOR`).
fn run_external_editor(
    term: &mut Terminal<TuiBackend>,
    reader_pause: &Arc<AtomicBool>,
    text: &str,
    app: &mut super::TuiApp,
) {
    let argv: Vec<String> = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();
    if argv.is_empty() {
        app.last_error = Some("No external editor: set $VISUAL or $EDITOR".into());
        return;
    }
    let file = std::env::temp_dir().join(format!("pi-rust-editor-{}.md", std::process::id()));
    if let Err(e) = write_private(&file, text) {
        app.last_error = Some(format!("editor: {e}"));
        return;
    }
    // Release the terminal: the editor owns the screen + stdin. Mouse
    // capture goes off too — while the editor runs it would keep receiving
    // mouse reports as escape-sequence garbage on the EDITOR's stdin
    // (bug round 1 #5).
    let _ = term.show_cursor();
    let _ = std::io::Write::flush(term.backend_mut());
    let _ = execute!(
        term.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen
    );
    let _ = terminal::disable_raw_mode();
    reader_pause.store(true, Ordering::SeqCst);
    let status = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .arg(&file)
        .status();
    reader_pause.store(false, Ordering::SeqCst);
    let edited = match status {
        Ok(s) if s.success() => std::fs::read_to_string(&file).ok(),
        _ => None,
    };
    let _ = std::fs::remove_file(&file);
    // Re-enter the TUI: the alt screen keeps the last frame (the ratatui
    // diff stays valid), raw mode + bracketed paste + mouse capture come
    // back (the release path disabled it).
    let _ = terminal::enable_raw_mode();
    let _ = execute!(
        term.backend_mut(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableMouseCapture
    );
    match edited {
        Some(edited) => {
            // Upstream: strip the BOM + one trailing newline.
            let edited = edited.strip_prefix('\u{feff}').unwrap_or(&edited);
            let edited = edited.strip_suffix('\n').unwrap_or(edited);
            app.input = edited.to_string();
            app.cursor = (
                app.input.matches('\n').count(),
                app.input
                    .rsplit('\n')
                    .next()
                    .map(|l| l.chars().count())
                    .unwrap_or(0),
            );
            app.history_idx = None;
            app.draft = None;
            app.scroll = 0;
        }
        None => {
            app.last_error = Some("The editor failed; the text is unchanged".into());
        }
    }
}

/// Write the editor's temp file private (0600 — it holds the user's
/// prompt text; upstream writes the mkdtemp file with mode 0o600).
/// `create_new` (O_CREAT|O_EXCL) refuses a pre-planted symlink at the
/// predictable pid name instead of following it (the old fs::write would
/// truncate through the link — a local attacker who predicts the pid
/// could overwrite any user-writable file with the prompt text), and the
/// 0600 mode lands BEFORE the content, so the prompt never has a
/// world-readable (umask 0644) window.
fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    Ok(())
}

/// WP-1102 (D6): the blocking pre-TUI project-trust prompt — the upstream
/// interactive "ask" step (step 7 of `resolveProjectTrusted`), shown before
/// the TUI owns the terminal. Reuses `picker::Picker` for input (the
/// `tui.select.*` keys, typed prefix filter) and row rendering; returns the
/// chosen option index, or `None` on cancel (the caller resolves a closed
/// prompt to "not trusted" — upstream returns `false` when no option is
/// selected).
pub fn run_trust_prompt(
    cwd: &str,
    agent_dir: &std::path::Path,
    options: &[crate::trust::TrustOption],
) -> anyhow::Result<Option<usize>> {
    let items: Vec<super::picker::PickerItem> = options
        .iter()
        .enumerate()
        .map(|(i, o)| super::picker::PickerItem {
            display: o.label.clone(),
            value: i.to_string(),
        })
        .collect();
    let mut picker = super::picker::Picker::new("Trust project folder?", items);
    // The user's keybindings (same load/fallback pattern as the TUI).
    let kb = crate::tui::keybindings::KeybindingManager::load(agent_dir).unwrap_or_default();

    let mut backend = CrosstermBackend::new(std::io::stdout());
    terminal::enable_raw_mode().context("enabling raw mode")?;
    execute!(backend, EnterAlternateScreen)?;
    let mut term = Terminal::new(backend).context("init terminal")?;

    // Stdin reader: crossterm's blocking poll+read into a channel (the same
    // pattern as run(), but a std channel — a plain blocking `recv` is safe
    // on this (runtime) thread; tokio's `blocking_recv` would panic).
    let (stdin_tx, stdin_rx) = std::sync::mpsc::channel::<TermEvent>();
    let reader_stop = Arc::new(AtomicBool::new(false));
    let reader_stop_r = reader_stop.clone();
    let reader = std::thread::spawn(move || loop {
        if reader_stop_r.load(Ordering::Relaxed) {
            break;
        }
        match event::poll(Duration::from_millis(50)) {
            Ok(true) => {
                if let Ok(ev) = event::read() {
                    if stdin_tx.send(ev).is_err() {
                        break;
                    }
                }
            }
            Ok(false) => {}
            Err(_) => break,
        }
    });

    let muted = Style::default().fg(Color::DarkGray);
    let accent = Style::default().fg(Color::Cyan);
    let result = (|| -> anyhow::Result<Option<usize>> {
        loop {
            if let Err(e) = term.autoresize() {
                eprintln!("[tui] resize: {e}");
            }
            term.draw(|f| {
                let mut lines: Vec<Line> = vec![
                    Line::from(Span::styled(
                        "Trust project folder?",
                        Style::default().add_modifier(Modifier::BOLD),
                    )),
                    Line::from(Span::styled(cwd.to_string(), muted)),
                    Line::from(Span::raw("")),
                    Line::from(Span::styled(
                        "This allows pi-rust to load the project's .pi settings, mcp.json and skills.",
                        muted,
                    )),
                    Line::from(Span::raw("")),
                ];
                // The picker's rows (its title line is replaced by the
                // header above).
                lines.extend(
                    picker
                        .render_rows(accent, Style::default(), muted)
                        .into_iter()
                        .skip(1),
                );
                lines.push(Line::from(Span::raw("")));
                lines.push(Line::from(Span::styled(
                    "\u{2191}\u{2193} choose \u{b7} enter ok \u{b7} esc cancel",
                    muted,
                )));
                Paragraph::new(lines).render(f.area(), f.buffer_mut());
            })?;
            match stdin_rx.recv() {
                Ok(TermEvent::Key(k)) => match picker.handle_key(&k, &kb) {
                    Some(super::picker::PickerOutcome::Selected { value, .. }) => {
                        return Ok(Some(value.parse::<usize>().unwrap_or(0)));
                    }
                    Some(super::picker::PickerOutcome::Cancelled) => return Ok(None),
                    None => {}
                },
                Ok(TermEvent::Resize(_, _)) => {}
                Ok(_) => {}
                // The reader exited (terminal error): treat as cancel.
                Err(_) => return Ok(None),
            }
        }
    })();

    // Always restore the terminal, even on error.
    reader_stop.store(true, Ordering::Relaxed);
    let _ = term.show_cursor();
    execute!(term.backend_mut(), LeaveAlternateScreen)?;
    let _ = terminal::disable_raw_mode();
    let _ = reader.join();
    result
}

/// E5S5 slice 2: build the TUI transcript from display messages (the
/// WP-609 resume render, shared by the resume/fork/clone/tree flows):
/// user + assistant lines, the assistant's thinking block as its own
/// (collapsible) line before the answer.
fn transcript_from_msgs(msgs: &[Value]) -> Vec<super::Msg> {
    let mut transcript = Vec::new();
    for m in msgs {
        let role: &'static str = match m.get("role").and_then(Value::as_str) {
            Some("assistant") => "assistant",
            _ => "user",
        };
        // E5S2: the assistant's thinking block renders as its own
        // (collapsible) line before the answer.
        if role == "assistant" {
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("thinking") {
                        if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                            transcript.push(super::Msg {
                                role: "thinking",
                                text: t.to_string(),
                            });
                        }
                    }
                }
            }
        }
        transcript.push(super::Msg {
            role,
            text: crate::session::extract_text(m),
        });
    }
    transcript
}

#[cfg(test)]
mod tests {
    // The prompt loop is PTY-tested end to end (tests/tui.rs); the in-crate
    // coverage for the picker input semantics lives in tui/picker.rs.

    /// Bug round 1 #2: the editor temp file was written with fs::write
    /// (follows a pre-planted symlink at the predictable pid name) and
    /// chmod'ed only afterwards (a 0644 read window for the prompt).
    #[cfg(unix)]
    #[test]
    fn editor_temp_file_refuses_symlinks_and_is_private_from_birth() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "pi-rust-e5s10-write-private-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A planted symlink: the open must fail, the target untouched.
        let victim = dir.join("victim");
        std::fs::write(&victim, "original").unwrap();
        let path = dir.join("pi-rust-editor-test.md");
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        let err = super::write_private(&path, "prompt text").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "original");
        // A fresh file: 0600 from birth (no world-readable window).
        std::fs::remove_file(&path).unwrap();
        super::write_private(&path, "secret prompt").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "secret prompt");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
