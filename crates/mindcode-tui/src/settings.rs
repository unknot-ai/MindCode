use crate::{
    input::Action,
    state::{clean, App, Phase},
};
use agent_client_protocol as acp;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

#[derive(Clone, Debug)]
pub(crate) struct Choice {
    pub value: String,
    pub name: String,
    pub description: String,
    pub provider: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Setting {
    pub id: String,
    pub current: String,
    pub choices: Vec<Choice>,
}

pub(crate) struct Picker {
    pub id: String,
    pub query: String,
    pub selected: usize,
    pub visible: bool,
}

impl Picker {
    pub fn matches(&self, setting: &Setting) -> Vec<usize> {
        let query = self.query.to_lowercase();
        setting
            .choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| {
                let searchable = format!(
                    "{}\n{}\n{}\n{}",
                    choice.name,
                    choice.value,
                    choice.provider.as_deref().unwrap_or_default(),
                    choice.model.as_deref().unwrap_or_default(),
                )
                .to_lowercase();
                query
                    .split_whitespace()
                    .all(|part| searchable.contains(part))
            })
            .map(|(index, _)| index)
            .collect()
    }

    pub fn append_query(&mut self, text: &str) {
        if self.id != "model" {
            return;
        }
        let text = clean(text).replace('\n', " ");
        let room = 256_usize.saturating_sub(self.query.chars().count());
        let text: String = text.chars().take(room).collect();
        if !text.is_empty() {
            self.query.push_str(&text);
            self.selected = 0;
            self.visible = false;
        }
    }
}

pub(crate) fn parse(options: Vec<acp::SessionConfigOption>) -> Vec<Setting> {
    let mut settings = Vec::new();
    for option in options {
        let id = option.id.to_string();
        if !matches!(id.as_str(), "model" | "permissions" | "heartbeat")
            || settings.iter().any(|setting: &Setting| setting.id == id)
        {
            continue;
        }
        let acp::SessionConfigKind::Select(select) = option.kind else {
            continue;
        };
        let mut values = match select.options {
            acp::SessionConfigSelectOptions::Ungrouped(values) => values,
            acp::SessionConfigSelectOptions::Grouped(groups) => {
                groups.into_iter().flat_map(|group| group.options).collect()
            }
            _ => continue,
        };
        let allowed: &[&str] = match id.as_str() {
            "permissions" => &["ask_user", "full_accept", "read_only"],
            "heartbeat" => &["on", "off"],
            _ => &[],
        };
        if !allowed.is_empty() {
            values.retain(|value| allowed.contains(&value.value.0.as_ref()));
            values.sort_by_key(|value| allowed.iter().position(|v| *v == value.value.0.as_ref()));
        }
        if values.is_empty() {
            continue;
        }
        let count = values.len();
        let mut seen = std::collections::HashSet::new();
        let mut choices = Vec::new();
        for value in values {
            if value.value.0.is_empty() || !seen.insert(value.value.clone()) {
                break;
            }
            let meta = value.meta.as_ref().and_then(|meta| meta.get("mindcode"));
            choices.push(Choice {
                value: value.value.to_string(),
                name: clean(&value.name)
                    .replace('\n', " ")
                    .chars()
                    .take(512)
                    .collect(),
                description: if allowed.is_empty() {
                    clean(value.description.as_deref().unwrap_or(""))
                        .chars()
                        .take(1024)
                        .collect()
                } else {
                    String::new()
                },
                provider: meta
                    .and_then(|meta| meta.get("provider"))
                    .and_then(|value| value.as_str())
                    .map(str::to_owned),
                model: meta
                    .and_then(|meta| meta.get("model"))
                    .and_then(|value| value.as_str())
                    .map(str::to_owned),
            });
        }
        if choices.len() != count
            || !choices
                .iter()
                .any(|choice| choice.value == select.current_value.0.as_ref())
        {
            continue;
        }
        settings.push(Setting {
            id,
            current: select.current_value.to_string(),
            choices,
        });
    }
    settings
}

impl App {
    pub fn setting(&self, id: &str) -> Option<&Setting> {
        self.settings.iter().find(|setting| setting.id == id)
    }

    pub fn apply_settings(&mut self, options: Vec<acp::SessionConfigOption>) {
        self.settings = parse(options);
        if let Some(setting) = self.setting("model") {
            if let Some(choice) = setting
                .choices
                .iter()
                .find(|choice| choice.value == setting.current)
            {
                self.model = choice.name.clone();
            }
        }
        self.picker = None;
        self.sync_slash();
    }

    pub fn permission_mode(&self) -> &str {
        self.setting("permissions")
            .and_then(|setting| {
                setting
                    .choices
                    .iter()
                    .find(|choice| choice.value == setting.current)
            })
            .map_or("managed by the agent", |choice| choice.name.as_str())
    }

    pub fn settings_command(&mut self, id: &str, args: &str) -> Action {
        let Some(setting) = self.setting(id) else {
            self.hint = "The agent does not offer this setting; input kept".into();
            return Action::None;
        };
        if args.is_empty() {
            let selected = setting
                .choices
                .iter()
                .position(|choice| choice.value == setting.current)
                .unwrap_or(0);
            self.picker = Some(Picker {
                id: id.into(),
                query: String::new(),
                selected,
                visible: false,
            });
            self.slash.dismiss(self.editor.text());
            return Action::None;
        }
        let value = if id == "model" {
            let mut arguments = args.split_whitespace();
            let provider = arguments.next();
            let model = arguments.next();
            if provider.is_none() || model.is_none() || arguments.next().is_some() {
                None
            } else {
                setting
                    .choices
                    .iter()
                    .find(|choice| {
                        choice.provider.as_deref() == provider && choice.model.as_deref() == model
                    })
                    .map(|choice| choice.value.clone())
            }
        } else {
            setting
                .choices
                .iter()
                .find(|choice| choice.value == args)
                .map(|choice| choice.value.clone())
        };
        let Some(value) = value else {
            self.hint = if id == "model" {
                "Usage: /model <provider> <model>; type /model to pick from the list"
            } else {
                "Usage: /permissions ask_user|full_accept|read_only; a read-only session cannot be raised"
            }
            .into();
            return Action::None;
        };
        self.change_setting(id.into(), value)
    }

    pub fn settings_key(&mut self, key: KeyEvent) -> Action {
        let picker = self.picker.as_mut().expect("picker");
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || ctrl && key.code == KeyCode::Char('c') {
            if key.code == KeyCode::Esc && !picker.query.is_empty() {
                picker.query.clear();
                picker.selected = 0;
                picker.visible = false;
            } else {
                self.picker = None;
                self.slash.dismiss(self.editor.text());
            }
            return Action::None;
        }
        if picker.id == "model" {
            match key.code {
                KeyCode::Backspace if key.modifiers.is_empty() => {
                    if picker.query.pop().is_some() {
                        picker.selected = 0;
                        picker.visible = false;
                    }
                    return Action::None;
                }
                KeyCode::Char('u') if ctrl => {
                    if !picker.query.is_empty() {
                        picker.query.clear();
                        picker.selected = 0;
                        picker.visible = false;
                    }
                    return Action::None;
                }
                KeyCode::Char(character)
                    if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
                {
                    picker.append_query(&character.to_string());
                    return Action::None;
                }
                _ => {}
            }
        }
        let picker = self.picker.as_ref().expect("picker");
        let id = picker.id.clone();
        let Some(setting) = self.setting(&id) else {
            self.picker = None;
            return Action::None;
        };
        let matches = picker.matches(setting);
        if matches.is_empty() {
            return Action::None;
        }
        let selected = picker.selected.min(matches.len() - 1);
        if key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && key.kind == KeyEventKind::Press
            && picker.visible
        {
            let value = setting.choices[matches[selected]].value.clone();
            return self.change_setting(id, value);
        }
        let next = match key.code {
            KeyCode::Up => (selected + matches.len() - 1) % matches.len(),
            KeyCode::Down => (selected + 1) % matches.len(),
            KeyCode::Home => 0,
            KeyCode::End => matches.len() - 1,
            KeyCode::PageUp => selected.saturating_sub(5),
            KeyCode::PageDown => (selected + 5).min(matches.len() - 1),
            _ => selected,
        };
        if next != selected {
            let picker = self.picker.as_mut().expect("picker");
            picker.selected = next;
            picker.visible = false;
        }
        Action::None
    }

    pub fn change_setting(&mut self, id: String, value: String) -> Action {
        if id == "heartbeat" {
            if self.heartbeat_pending {
                return Action::None;
            }
            if !matches!(value.as_str(), "on" | "off") {
                self.hint = "Unsupported heartbeat state".into();
                return Action::None;
            }
            self.picker = None;
            return self.heartbeat_request(Some(value == "on"));
        }
        if self.phase != Phase::Ready || self.pending_setting.is_some() {
            self.hint = "Finish the current turn before changing settings; input kept".into();
            return Action::None;
        }
        let Some(setting) = self.setting(&id) else {
            return Action::None;
        };
        if !setting.choices.iter().any(|choice| choice.value == value) {
            return Action::None;
        }
        if setting.current == value {
            self.picker = None;
            self.hint = "Already the current setting; input kept".into();
            return Action::None;
        }
        let draft = self.editor.text().to_owned();
        self.pending_setting = Some(draft.clone());
        self.picker = None;
        self.phase = Phase::Connecting;
        self.hint = "Changing the session setting, waiting for the agent…".into();
        Action::SetConfig { id, value, draft }
    }

    pub fn configured(
        &mut self,
        draft: String,
        result: Result<Vec<acp::SessionConfigOption>, String>,
    ) {
        if self.pending_setting.as_ref() != Some(&draft) {
            return;
        }
        self.pending_setting = None;
        if self.phase == Phase::Connecting {
            self.phase = Phase::Ready;
        }
        match result {
            Ok(options) => {
                self.apply_settings(options);
                if self.editor.text() == draft {
                    self.clear_editor();
                }
                self.hint = "Session setting updated; history kept".into();
            }
            Err(error) => {
                self.hint = format!(
                    "Setting change failed; previous setting and draft kept: {}",
                    clean(&error)
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    fn fixture() -> App {
        let mut app = App::new("workspace".into());
        app.new_session("session".into(), "Default".into());
        app.settings = vec![Setting {
            id: "model".into(),
            current: "local/default".into(),
            choices: vec![
                Choice {
                    value: "local/default".into(),
                    name: "Default".into(),
                    description: String::new(),
                    provider: Some("local".into()),
                    model: Some("default".into()),
                },
                Choice {
                    value: "openai/opaque".into(),
                    name: "Reasoner".into(),
                    description: String::new(),
                    provider: Some("OpenAI".into()),
                    model: Some("codex-next".into()),
                },
                Choice {
                    value: "lab/text".into(),
                    name: "实验中文模型".into(),
                    description: String::new(),
                    provider: Some("lab".into()),
                    model: Some("v3".into()),
                },
            ],
        }];
        app.editor.set_text("原有草稿");
        assert_eq!(app.settings_command("model", ""), Action::None);
        app
    }

    fn key(app: &mut App, code: KeyCode) -> Action {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn render(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| crate::view::draw(frame, app))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn search_matches_names_provider_and_ids_then_confirms_the_original_choice() {
        for (query, expected) in [
            ("OPENAI CODEX-NEXT", "openai/opaque"),
            ("openai/opaque", "openai/opaque"),
            ("中文", "lab/text"),
            ("lab/text", "lab/text"),
        ] {
            let mut app = fixture();
            render(&mut app, 80, 24);
            app.paste(query);
            assert_eq!(app.editor.text(), "原有草稿");
            assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
            render(&mut app, 80, 24);
            assert_eq!(
                key(&mut app, KeyCode::Enter),
                Action::SetConfig {
                    id: "model".into(),
                    value: expected.into(),
                    draft: "原有草稿".into(),
                },
                "{query}",
            );
        }
    }

    #[test]
    fn no_results_cannot_confirm_and_escape_clears_search_before_closing() {
        let mut app = fixture();
        app.paste("missing model");
        let screen = render(&mut app, 40, 12);
        assert!(screen.contains("No matching models"), "{screen}");
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        assert!(app.pending_setting.is_none());
        assert_eq!(key(&mut app, KeyCode::Esc), Action::None);
        let picker = app.picker.as_ref().unwrap();
        assert!(picker.query.is_empty() && !picker.visible);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        assert_eq!(key(&mut app, KeyCode::Esc), Action::None);
        assert!(app.picker.is_none());
        assert_eq!(app.editor.text(), "原有草稿");
    }

    #[test]
    fn query_editing_accepts_digits_and_unicode_without_touching_the_draft() {
        let mut app = fixture();
        for character in "中文3".chars() {
            key(&mut app, KeyCode::Char(character));
        }
        assert_eq!(app.picker.as_ref().unwrap().query, "中文3");
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.picker.as_ref().unwrap().query, "中文");
        app.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(app.picker.as_ref().unwrap().query.is_empty());
        app.paste("OpenAI\nCODEX-NEXT");
        assert_eq!(app.picker.as_ref().unwrap().query, "OpenAI CODEX-NEXT");
        assert_eq!(app.editor.text(), "原有草稿");
    }

    #[test]
    fn changed_selection_waits_for_a_paint_and_short_windows_keep_controls() {
        let mut app = fixture();
        let screen = render(&mut app, 24, 8);
        assert!(screen.contains("✓ Default"), "{screen}");
        assert!(
            screen.contains("Enter") && screen.contains("Esc"),
            "{screen}"
        );
        assert!(app.picker.as_ref().unwrap().visible);
        key(&mut app, KeyCode::Down);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        render(&mut app, 20, 6);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        render(&mut app, 40, 12);
        assert_eq!(
            app.key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                KeyEventKind::Repeat,
            )),
            Action::None,
        );
        assert!(matches!(
            key(&mut app, KeyCode::Enter),
            Action::SetConfig { value, .. } if value == "openai/opaque"
        ));
    }

    #[test]
    fn a_long_selected_description_can_be_read_after_enlarging_the_window() {
        let mut app = fixture();
        app.settings[0].choices[1].description = "Capability details ".repeat(50);
        app.paste("Reasoner");
        render(&mut app, 40, 12);
        assert!(!app.picker.as_ref().unwrap().visible);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        render(&mut app, 80, 40);
        assert!(app.picker.as_ref().unwrap().visible);
        assert!(matches!(
            key(&mut app, KeyCode::Enter),
            Action::SetConfig { value, .. } if value == "openai/opaque"
        ));
    }

    #[test]
    fn model_card_width_fits_the_catalog_and_stays_stable_during_search() {
        let mut app = fixture();
        app.editor.set_text("unsent draft");
        app.settings[0].choices[1].name = "Reasoner with a longer model name and context".into();
        render(&mut app, 120, 40);
        let initial = app.popups.last().unwrap().area;
        assert!(initial.width > 44 && initial.width <= 76);
        app.paste("Default");
        let screen = render(&mut app, 120, 40);
        assert_eq!(app.popups.last().unwrap().area.width, initial.width);
        assert_eq!(app.popups.last().unwrap().area.x, initial.x);
        assert!(screen.contains("unsent draft"));
        assert!(app.picker.as_ref().unwrap().visible);
        render(&mut app, 24, 8);
        assert!(app.popups.last().unwrap().area.width <= 22);
        assert_eq!(app.editor.text(), "unsent draft");
    }
}
