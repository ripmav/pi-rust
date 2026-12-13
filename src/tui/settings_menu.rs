//! E5S10: the `/settings` menu — the v0 settings surface (the E5S21
//! `settings.json` key set) editable in-TUI; the terminal writes the merge
//! back to `<agentDir>/settings.json` (upstream: the settings selector
//! collects changes and proposes one patch — v0 writes each change at once).
//!
//! Bool fields toggle on Enter; text/number fields open an inline edit
//! (the typed buffer replaces the field value). The menu is modal: keys are
//! routed here while it is open (like the dialog/pane guards in `TuiApp`).
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::{json, Value};

/// The editable value kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bool,
    Text,
    Number,
}

/// One settings field: its `settings.json` key path, the display value and
/// whether the key is explicitly set (unset fields show the upstream
/// default).
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsField {
    /// The key path in settings.json (e.g. `["compaction", "enabled"]`).
    pub path: Vec<String>,
    pub label: String,
    pub kind: Kind,
    /// The display value ("(default)" when unset).
    pub value: String,
    /// Explicitly set in settings.json.
    pub set: bool,
}

impl SettingsField {
    fn text(path: &str, label: &str, value: Option<String>, kind: Kind) -> Self {
        let set = value.is_some();
        Self {
            path: path.split('.').map(str::to_string).collect(),
            label: label.to_string(),
            kind,
            value: value.unwrap_or_else(|| "(default)".into()),
            set,
        }
    }

    /// The value the editor opens with (unset → the upstream default).
    pub fn edit_initial(&self) -> String {
        if self.set {
            self.value.clone()
        } else {
            match self.kind {
                Kind::Bool => "false".into(),
                Kind::Number => match self.path.last().map(String::as_str) {
                    Some("reserveTokens") => "16384".into(),
                    Some("keepRecentTokens") => "20000".into(),
                    _ => "0".into(),
                },
                Kind::Text => String::new(),
            }
        }
    }

    /// The display value after a save (strings keep their raw text —
    /// the JSON quoting is the file's business, not the menu's).
    pub fn updated(&mut self, value: Value) {
        self.value = match &value {
            Value::String(s) if s.is_empty() => "(default)".into(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        self.set = true;
    }
}

/// The v0 settings surface (the brief's E5S21 set), in menu order.
pub fn fields_from_config(cfg: &crate::config::AgentConfig) -> Vec<SettingsField> {
    let comp = cfg.compaction.as_ref();
    vec![
        SettingsField::text("theme", "theme", cfg.theme.clone(), Kind::Text),
        SettingsField::text(
            "defaultProvider",
            "defaultProvider",
            cfg.default_provider.clone(),
            Kind::Text,
        ),
        SettingsField::text(
            "defaultModel",
            "defaultModel",
            cfg.default_model.clone(),
            Kind::Text,
        ),
        SettingsField::text(
            "defaultThinkingLevel",
            "defaultThinkingLevel",
            cfg.default_thinking_level.clone(),
            Kind::Text,
        ),
        SettingsField::text(
            "sessionDir",
            "sessionDir",
            cfg.session_dir.clone(),
            Kind::Text,
        ),
        SettingsField::text(
            "defaultTools",
            "defaultTools",
            cfg.default_tools
                .as_ref()
                .map(|t| t.join(","))
                .filter(|t| !t.is_empty()),
            Kind::Text,
        ),
        SettingsField {
            path: vec!["compaction".into(), "enabled".into()],
            label: "compaction.enabled".into(),
            kind: Kind::Bool,
            value: comp
                .and_then(|c| c.enabled)
                .map(|b| b.to_string())
                .unwrap_or_else(|| "true".into()),
            set: comp.and_then(|c| c.enabled).is_some(),
        },
        SettingsField {
            path: vec!["compaction".into(), "reserveTokens".into()],
            label: "compaction.reserveTokens".into(),
            kind: Kind::Number,
            value: comp
                .and_then(|c| c.reserve_tokens)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "(default)".into()),
            set: comp.and_then(|c| c.reserve_tokens).is_some(),
        },
        SettingsField {
            path: vec!["compaction".into(), "keepRecentTokens".into()],
            label: "compaction.keepRecentTokens".into(),
            kind: Kind::Number,
            value: comp
                .and_then(|c| c.keep_recent_tokens)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "(default)".into()),
            set: comp.and_then(|c| c.keep_recent_tokens).is_some(),
        },
        SettingsField::text("shellPath", "shellPath", cfg.shell_path.clone(), Kind::Text),
        SettingsField {
            path: vec!["hideThinkingBlock".into()],
            label: "hideThinkingBlock".into(),
            kind: Kind::Bool,
            value: cfg
                .hide_thinking_block
                .map(|b| b.to_string())
                .unwrap_or_else(|| "false".into()),
            set: cfg.hide_thinking_block.is_some(),
        },
    ]
}

/// What a menu key produced.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsAction {
    /// Esc on the field list: the menu closes (no write).
    Closed,
    /// The field at `field` changed; the terminal writes the merge into
    /// settings.json and applies the live effects.
    Save {
        field: usize,
        path: Vec<String>,
        value: Value,
    },
    /// A typed value the field rejects (a non-number in a number field).
    Error(String),
}

/// The open `/settings` menu.
pub struct SettingsMenu {
    pub fields: Vec<SettingsField>,
    pub sel: usize,
    /// The inline edit buffer (None = the field list).
    pub editing: Option<String>,
}

impl SettingsMenu {
    pub fn new(fields: Vec<SettingsField>) -> Self {
        Self {
            fields,
            sel: 0,
            editing: None,
        }
    }

    /// One key while the menu is open.
    pub fn handle_key(&mut self, k: &crossterm::event::KeyEvent) -> Option<SettingsAction> {
        use crossterm::event::{KeyCode, KeyModifiers};
        if let Some(buf) = self.editing.take() {
            // Inline edit: chars append, backspace deletes, Enter commits,
            // Esc cancels (the field keeps its old value).
            match k.code {
                KeyCode::Esc => return None,
                KeyCode::Enter => {
                    let field = &self.fields[self.sel];
                    let value = match field.kind {
                        Kind::Bool => json!(buf == "true"),
                        Kind::Text => json!(buf),
                        Kind::Number => match buf.trim().parse::<u64>() {
                            Ok(n) => json!(n),
                            Err(_) => {
                                self.editing = Some(buf);
                                return Some(SettingsAction::Error(format!(
                                    "{}: not a number",
                                    field.label
                                )));
                            }
                        },
                    };
                    let path = field.path.clone();
                    let field_idx = self.sel;
                    self.fields[field_idx].updated(value.clone());
                    return Some(SettingsAction::Save {
                        field: field_idx,
                        path,
                        value,
                    });
                }
                KeyCode::Char(c)
                    if !k.modifiers.contains(KeyModifiers::CONTROL)
                        && !k.modifiers.contains(KeyModifiers::ALT) =>
                {
                    let mut buf = buf;
                    buf.push(c);
                    self.editing = Some(buf);
                }
                KeyCode::Backspace => {
                    let mut buf = buf;
                    buf.pop();
                    self.editing = Some(buf);
                }
                _ => self.editing = Some(buf),
            }
            return None;
        }
        match k.code {
            KeyCode::Up => {
                self.sel = if self.sel == 0 {
                    self.fields.len().saturating_sub(1)
                } else {
                    self.sel - 1
                };
            }
            KeyCode::Down => {
                self.sel = (self.sel + 1) % self.fields.len().max(1);
            }
            KeyCode::Enter => {
                let field = &self.fields[self.sel];
                match field.kind {
                    Kind::Bool => {
                        let next = field.value != "true";
                        let value = json!(next);
                        let path = field.path.clone();
                        let idx = self.sel;
                        self.fields[idx].updated(value.clone());
                        return Some(SettingsAction::Save {
                            field: idx,
                            path,
                            value,
                        });
                    }
                    Kind::Text | Kind::Number => {
                        self.editing = Some(field.edit_initial());
                    }
                }
            }
            KeyCode::Esc => return Some(SettingsAction::Closed),
            _ => {}
        }
        None
    }

    /// The menu rows (the transcript-area overlay, picker-style).
    pub fn render_lines(&self, accent: Style, muted: Style) -> Vec<Line<'_>> {
        let mut lines = vec![
            Line::from(Span::styled(
                "Settings (enter edit/toggle · esc close)",
                accent,
            )),
            Line::from(Span::raw("")),
        ];
        for (i, f) in self.fields.iter().enumerate() {
            let editing = self.editing.is_some() && i == self.sel;
            let value = if editing {
                format!("{}_", self.editing.as_deref().unwrap_or(""))
            } else {
                f.value.clone()
            };
            let row = format!(
                "{} {} = {}",
                if i == self.sel { "▸" } else { " " },
                f.label,
                value
            );
            let style = if i == self.sel { accent } else { muted };
            lines.push(Line::from(Span::styled(row, style)));
        }
        lines
    }
}

/// Write one setting into `<agentDir>/settings.json`, merging over the
/// existing document (unknown keys survive — the file round-trips through
/// `serde_json::Value`). A malformed existing file is an error naming the
/// path (the E5S21 rule).
pub fn write_setting(
    agent_dir: &std::path::Path,
    path: &[String],
    value: Value,
) -> Result<(), String> {
    let file = agent_dir.join("settings.json");
    let mut doc = if file.exists() {
        let raw = std::fs::read_to_string(&file)
            .map_err(|e| format!("reading {}: {e}", file.display()))?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw).map_err(|e| format!("parsing {}: {e}", file.display()))?
        }
    } else {
        json!({})
    };
    let mut cur = &mut doc;
    for (i, key) in path.iter().enumerate() {
        if i + 1 == path.len() {
            let obj = cur
                .as_object_mut()
                .ok_or_else(|| format!("settings.json: {} is not an object", file.display()))?;
            obj.insert(key.clone(), value.clone());
            break;
        }
        let obj = cur
            .as_object_mut()
            .ok_or_else(|| format!("settings.json: {} is not an object", file.display()))?;
        cur = obj.entry(key.clone()).or_insert_with(|| json!({}));
    }
    std::fs::write(
        &file,
        serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string()),
    )
    .map_err(|e| format!("writing {}: {e}", file.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn menu() -> SettingsMenu {
        SettingsMenu::new(fields_from_config(&Default::default()))
    }

    #[test]
    fn field_set_covers_the_v0_surface_in_order() {
        let fields = menu();
        let labels: Vec<&str> = fields.fields.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "theme",
                "defaultProvider",
                "defaultModel",
                "defaultThinkingLevel",
                "sessionDir",
                "defaultTools",
                "compaction.enabled",
                "compaction.reserveTokens",
                "compaction.keepRecentTokens",
                "shellPath",
                "hideThinkingBlock",
            ]
        );
        // Unset fields show the upstream defaults.
        assert_eq!(fields.fields[6].value, "true");
        assert_eq!(fields.fields[10].value, "false");
        assert!(!fields.fields[0].set);
    }

    #[test]
    fn bool_toggles_and_text_edits_commit() {
        let mut m = menu();
        // hideThinkingBlock is the last field.
        m.sel = 10;
        match m.handle_key(&key(KeyCode::Enter)) {
            Some(SettingsAction::Save { field, value, path }) => {
                assert_eq!(field, 10);
                assert_eq!(value, json!(true));
                assert_eq!(path, vec!["hideThinkingBlock"]);
            }
            other => panic!("expected save, got {other:?}"),
        }
        assert_eq!(m.fields[10].value, "true");
        assert!(m.fields[10].set);

        // Text field: enter edit, type, enter commits.
        m.sel = 0;
        assert!(m.handle_key(&key(KeyCode::Enter)).is_none());
        assert_eq!(m.editing.as_deref(), Some(""));
        for c in "light".chars() {
            m.handle_key(&key(KeyCode::Char(c)));
        }
        match m.handle_key(&key(KeyCode::Enter)) {
            Some(SettingsAction::Save { field, value, .. }) => {
                assert_eq!(field, 0);
                assert_eq!(value, json!("light"));
            }
            other => panic!("expected save, got {other:?}"),
        }
        assert_eq!(m.fields[0].value, "light");

        // A bad number is rejected, the edit buffer survives (it opened
        // on the upstream default — editing keeps what was there).
        m.sel = 7;
        m.handle_key(&key(KeyCode::Enter));
        m.handle_key(&key(KeyCode::Char('x')));
        match m.handle_key(&key(KeyCode::Enter)) {
            Some(SettingsAction::Error(e)) => assert!(e.contains("not a number")),
            other => panic!("expected error, got {other:?}"),
        }
        assert_eq!(m.editing.as_deref(), Some("16384x"));
        // Esc cancels the edit (the old value stays).
        m.handle_key(&key(KeyCode::Esc));
        assert!(m.editing.is_none());
        assert_eq!(m.fields[7].value, "(default)");
    }

    #[test]
    fn esc_closes_and_navigation_wraps() {
        let mut m = menu();
        m.handle_key(&key(KeyCode::Up));
        assert_eq!(m.sel, 10);
        m.handle_key(&key(KeyCode::Down));
        assert_eq!(m.sel, 0);
        assert_eq!(
            m.handle_key(&key(KeyCode::Esc)),
            Some(SettingsAction::Closed)
        );
    }

    #[test]
    fn write_setting_merges_nested_keys_and_keeps_unknowns() {
        let dir = std::env::temp_dir().join(format!("pi-rust-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"theme":"dark","unknownKey":42}"#,
        )
        .unwrap();
        write_setting(
            &dir,
            &["compaction".to_string(), "enabled".to_string()],
            json!(false),
        )
        .unwrap();
        write_setting(&dir, &["hideThinkingBlock".to_string()], json!(true)).unwrap();
        let doc: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(doc["theme"], json!("dark"));
        assert_eq!(doc["unknownKey"], json!(42));
        assert_eq!(doc["compaction"]["enabled"], json!(false));
        assert_eq!(doc["hideThinkingBlock"], json!(true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_setting_malformed_file_errors_with_path() {
        let dir = std::env::temp_dir().join(format!("pi-rust-settings-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), "{not json").unwrap();
        let err = write_setting(&dir, &["theme".to_string()], json!("dark")).unwrap_err();
        assert!(err.contains("settings.json"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
