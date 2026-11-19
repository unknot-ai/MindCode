use crate::{
    input::Action,
    state::{clean, App, Phase},
};
use serde_json::Value;

impl App {
    pub fn heartbeat_request(&mut self, enabled: Option<bool>) -> Action {
        if matches!(
            self.phase,
            Phase::Connecting | Phase::Setup | Phase::Disconnected
        ) {
            self.hint = "Connect to a session before opening /heartbeat".into();
            return Action::None;
        }
        if self.heartbeat_pending {
            return Action::None;
        }
        if enabled.is_none() {
            self.settings_command("heartbeat", "");
        }
        self.heartbeat_pending = true;
        self.hint = if enabled.is_some() {
            "Changing heartbeat state…"
        } else {
            "Reading heartbeat state…"
        }
        .into();
        Action::Heartbeat(enabled)
    }

    pub fn heartbeat_reply(&mut self, result: Result<Value, String>) {
        if !self.heartbeat_pending {
            return;
        }
        self.heartbeat_pending = false;
        let enabled = match result {
            Ok(status) => match status["enabled"].as_bool() {
                Some(enabled) => Ok(enabled),
                None => Err("Invalid response; reopen /heartbeat to check its state".into()),
            },
            Err(error) => Err(error),
        };
        let enabled = match enabled {
            Ok(enabled) => enabled,
            Err(error) => {
                if self.picker.as_ref().is_some_and(|p| p.id == "heartbeat") {
                    self.picker = None;
                }
                self.hint = format!("Heartbeat: {}", clean(&error));
                return;
            }
        };
        if let Some(setting) = self.settings.iter_mut().find(|s| s.id == "heartbeat") {
            setting.current = if enabled { "on" } else { "off" }.into();
            if let Some(picker) = self.picker.as_mut().filter(|p| p.id == "heartbeat") {
                picker.selected = setting
                    .choices
                    .iter()
                    .position(|c| c.value == setting.current)
                    .unwrap_or(0);
                picker.visible = false;
            }
        }
        self.hint = format!("Heartbeat {}", if enabled { "ON" } else { "OFF" });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{backend::TestBackend, Terminal};
    use serde_json::json;

    fn fixture() -> App {
        let mut app = App::new("workspace".into());
        app.new_session("s".into(), "m".into());
        app.apply_settings(serde_json::from_value(json!([{"id":"heartbeat","name":"Heartbeat","type":"select","currentValue":"off","options":[{"value":"off","name":"Off"},{"value":"on","name":"On"}]}])).unwrap());
        app.editor.set_text("keep draft");
        app
    }

    fn key(app: &mut App, code: KeyCode) -> Action {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn render(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| crate::view::draw(f, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn direct_switch_waits_for_state_and_fresh_paint_then_updates_without_a_dashboard() {
        let mut app = fixture();
        assert_eq!(app.heartbeat_request(None), Action::Heartbeat(None));
        assert_eq!(app.picker.as_ref().unwrap().id, "heartbeat");
        render(&mut app);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        app.heartbeat_reply(Ok(json!({"enabled":false})));
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        let screen = render(&mut app);
        assert!(screen.contains("✓ OFF") && screen.contains("ON"));
        assert!(!screen.contains("Next wake") && !screen.contains("Recent triggers"));
        key(&mut app, KeyCode::Up);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        // Heartbeat can be disabled or enabled while a task is running.
        app.phase = Phase::Running;
        render(&mut app);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::Heartbeat(Some(true)));
        app.heartbeat_reply(Ok(
            json!({"enabled":true,"recent":[{"reason":"check training"}]}),
        ));
        assert_eq!(app.setting("heartbeat").unwrap().current, "on");
        assert_eq!(app.editor.text(), "keep draft");
        assert!(app.picker.is_none() && app.dialog.is_none());
        assert!(app.entries.is_empty());
        assert_eq!(app.hint, "Heartbeat ON");
    }

    #[test]
    fn late_reply_never_reopens_a_closed_picker_or_replaces_another_panel() {
        let mut app = fixture();
        app.heartbeat_request(None);
        key(&mut app, KeyCode::Esc);
        app.dialog = Some(crate::state::Dialog {
            title: "Help".into(),
            text: "help".into(),
            scroll: 0,
        });
        app.heartbeat_reply(Ok(json!({"enabled":true})));
        assert!(app.picker.is_none());
        assert_eq!(app.dialog.as_ref().unwrap().title, "Help");
        assert_eq!(app.setting("heartbeat").unwrap().current, "on");
        assert_eq!(app.editor.text(), "keep draft");
    }

    #[test]
    fn requests_are_serial_and_invalid_or_failed_responses_preserve_the_last_state() {
        let mut app = fixture();
        for result in [
            Err("timeout; outcome unknown".into()),
            Ok(json!({"enabled":"yes"})),
        ] {
            assert_eq!(app.heartbeat_request(None), Action::Heartbeat(None));
            assert_eq!(app.heartbeat_request(Some(true)), Action::None);
            app.heartbeat_reply(result);
            assert!(app.picker.is_none() && app.dialog.is_none());
            assert_eq!(app.setting("heartbeat").unwrap().current, "off");
            assert_eq!(app.editor.text(), "keep draft");
        }
        app.phase = Phase::Disconnected;
        assert_eq!(app.heartbeat_request(Some(true)), Action::None);
        assert!(!app.heartbeat_pending);
    }
}
