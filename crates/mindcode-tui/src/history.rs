use crate::presentation::{chrome::AgentViewLayout, panels, theme::Theme};
use crate::{
    input::Action,
    state::{clean, App, Phase},
};
use agent_client_protocol as acp;
use ratatui::{layout::Rect, widgets::Paragraph, Frame};

pub(crate) struct Picker {
    pub request: u64,
    pub sessions: Vec<acp::SessionInfo>,
    pub selected: usize,
    pub loading: bool,
    pub error: Option<String>,
    pub visible: bool,
}

impl Picker {
    pub fn select(&mut self, selected: usize) {
        let selected = selected.min(self.sessions.len().saturating_sub(1));
        if self.selected != selected {
            self.selected = selected;
            self.visible = false;
        }
    }

    pub fn move_selection(&mut self, down: bool, step: usize) {
        self.select(if down {
            self.selected.saturating_add(step)
        } else {
            self.selected.saturating_sub(step)
        });
    }
}

impl App {
    pub fn resume_command(&mut self, args: &str) -> Action {
        if self.has_pending_inputs() {
            self.hint = "Handle the queued messages before resuming a session".into();
            return Action::None;
        }
        if !args.is_empty() {
            self.hint = "/resume takes no arguments; pick a session from the list".into();
            return Action::None;
        }
        if self.phase != Phase::Ready || !self.load_session {
            self.hint = "Finish the current turn first; input kept".into();
            return Action::None;
        }
        if !self.list_sessions {
            self.hint = "This agent cannot list saved sessions".into();
            return Action::None;
        }
        self.history_request = self.history_request.wrapping_add(1);
        self.history_picker = Some(Picker {
            request: self.history_request,
            sessions: Vec::new(),
            selected: 0,
            loading: true,
            error: None,
            visible: false,
        });
        self.slash.dismiss(self.editor.text());
        Action::ListSessions(self.history_request)
    }

    pub fn sessions_listed(&mut self, request: u64, result: Result<Vec<acp::SessionInfo>, String>) {
        let Some(picker) = self
            .history_picker
            .as_mut()
            .filter(|picker| picker.request == request)
        else {
            return;
        };
        picker.loading = false;
        picker.visible = false;
        match result {
            Ok(mut sessions) => {
                sessions.retain(|info| {
                    info.session_id.to_string() != self.session_id
                        && crate::state::valid_session_id(&info.session_id.to_string())
                        && info.cwd == std::path::Path::new(&self.workspace)
                });
                picker.sessions = sessions;
                picker.selected = 0;
            }
            Err(error) => picker.error = Some(clean(&error)),
        }
    }

    pub fn confirm_history(&mut self) -> Action {
        if self.phase != Phase::Ready || !self.load_session || !self.list_sessions {
            return Action::None;
        }
        let id = self
            .history_picker
            .as_ref()
            .filter(|picker| picker.visible && !picker.loading && picker.error.is_none())
            .and_then(|picker| picker.sessions.get(picker.selected))
            .map(|info| info.session_id.to_string());
        let Some(id) = id else {
            return Action::None;
        };
        self.pending_resume = Some(self.editor.text().to_owned());
        self.history_picker = None;
        self.phase = Phase::Connecting;
        self.hint = "Restoring the session; transcript and draft kept…".into();
        Action::LoadSession(id)
    }
}

pub(crate) fn draw(frame: &mut Frame<'_>, app: &mut App, layout: &AgentViewLayout) {
    let picker = app.history_picker.as_mut().expect("history picker");
    let labels: Vec<_> = picker
        .sessions
        .iter()
        .map(|info| {
            let title = info.title.as_deref().unwrap_or("Untitled session");
            let updated = info.updated_at.as_deref().unwrap_or("unknown time");
            format!(
                "{}\n{} · {}",
                clean(title).replace('\n', " "),
                clean(updated).replace('\n', " "),
                clean(&info.session_id.to_string())
            )
        })
        .collect();
    let width = crate::popup::width(layout).saturating_sub(4);
    let selected_rows = labels.get(picker.selected).map_or(0, |label| {
        panels::permission_options_height(std::slice::from_ref(label), width)
    });
    let rows = panels::permission_options_height(&labels, width)
        .clamp(3, 12)
        .max(selected_rows);
    let area =
        crate::popup::above_prompt(layout, crate::popup::width(layout), rows.saturating_add(4));
    app.popups.push(crate::popup::Region {
        kind: crate::popup::Kind::History,
        area,
        content: Rect::default(),
    });
    let body = panels::panel(frame.buffer_mut(), area, "Resume a session");
    let message = if frame.area().width < 32 || frame.area().height < 10 || body.height < 3 {
        Some("Window too small".to_string())
    } else if picker.loading {
        Some("Loading saved sessions…".to_string())
    } else if let Some(error) = &picker.error {
        Some(format!("Could not load: {error}\nEsc to close, then retry"))
    } else if picker.sessions.is_empty() {
        Some("No other saved sessions in this workspace".to_string())
    } else {
        None
    };
    if let Some(message) = message {
        frame.render_widget(Paragraph::new(message), body);
        return;
    }
    let choices_area = Rect {
        height: body.height.saturating_sub(2),
        ..body
    };
    app.popups.last_mut().expect("history region").content = choices_area;
    panels::permission_options(frame.buffer_mut(), choices_area, &labels, picker.selected);
    let height = panels::permission_options_height(
        std::slice::from_ref(&labels[picker.selected]),
        choices_area.width,
    );
    picker.visible = !choices_area.is_empty() && choices_area.height >= height;
    let hint = if picker.visible {
        "↑↓/wheel · Enter resume · Esc cancel"
    } else {
        "Window too small to confirm · Esc cancel"
    };
    frame.render_widget(
        Paragraph::new(hint).style(Theme::current().muted()),
        Rect::new(body.x, body.bottom().saturating_sub(1), body.width, 1),
    );
}
