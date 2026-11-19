use crate::presentation::{chrome::AgentViewLayout, panels, text, theme::Theme};
use crate::{
    input::Action,
    state::{clean, App, Phase},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};
use serde_json::{json, Value};
use std::fmt;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, PartialEq)]
pub(crate) enum Operation {
    Methods,
    ApiKey { provider: String, key: String },
    Start { provider: String },
    Wait { attempt: String },
    Models { provider: String },
    Select { provider: String, model: String },
    Cancel { attempt: Option<String> },
}

impl Operation {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Methods => "methods",
            Self::ApiKey { .. } => "api_key",
            Self::Start { .. } => "oauth_start",
            Self::Wait { .. } => "oauth_wait",
            Self::Models { .. } => "models",
            Self::Select { .. } => "select",
            Self::Cancel { .. } => "cancel",
        }
    }

    pub fn params(&self) -> Value {
        let mut params = json!({"action": self.name()});
        match self {
            Self::ApiKey { provider, key } => {
                params["provider"] = provider.clone().into();
                params["key"] = key.clone().into();
            }
            Self::Start { provider } | Self::Models { provider } => {
                params["provider"] = provider.clone().into();
            }
            Self::Wait { attempt } => params["attemptId"] = attempt.clone().into(),
            Self::Select { provider, model } => {
                params["provider"] = provider.clone().into();
                params["model"] = model.clone().into();
            }
            Self::Cancel {
                attempt: Some(attempt),
            } => params["attemptId"] = attempt.clone().into(),
            Self::Methods | Self::Cancel { attempt: None } => {}
        }
        params
    }
}

/// Debug output never contains credentials or authorization URLs.
#[derive(Clone, PartialEq)]
pub(crate) struct Request {
    pub id: u64,
    pub operation: Operation,
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginRequest")
            .field("id", &self.id)
            .field("action", &self.operation.name())
            .finish()
    }
}

struct Method {
    id: String,
    name: String,
}

struct Provider {
    id: String,
    name: String,
    methods: Vec<Method>,
}

struct Model {
    id: String,
    name: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Providers,
    Methods,
    Key,
    Waiting,
    Models,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    Methods,
    Key,
    Start,
    Wait,
    Models,
    Select,
}

pub(crate) struct Panel {
    step: Step,
    providers: Vec<Provider>,
    provider: usize,
    method: usize,
    models: Vec<Model>,
    search: String,
    selected: usize,
    key: String,
    pending: Option<(u64, Pending)>,
    attempt: Option<String>,
    url: Option<String>,
    browser_notice: Option<String>,
    link_scroll: usize,
    error: Option<String>,
    error_expanded: bool,
    error_scroll: usize,
    pub visible: bool,
}

impl Panel {
    fn new() -> Self {
        Self {
            step: Step::Waiting,
            providers: vec![],
            provider: 0,
            method: 0,
            models: vec![],
            search: String::new(),
            selected: 0,
            key: String::new(),
            pending: None,
            attempt: None,
            url: None,
            browser_notice: None,
            link_scroll: 0,
            error: None,
            error_expanded: false,
            error_scroll: 0,
            visible: false,
        }
    }

    fn provider(&self) -> &Provider {
        &self.providers[self.provider]
    }

    fn labels(&self) -> Vec<String> {
        match self.step {
            Step::Providers if self.providers.is_empty() => {
                vec!["Retry loading providers".into()]
            }
            Step::Providers => self.providers.iter().map(|p| p.name.clone()).collect(),
            Step::Methods => self
                .provider()
                .methods
                .iter()
                .map(|m| m.name.clone())
                .collect(),
            Step::Models if self.models.is_empty() => vec!["Retry loading models".into()],
            Step::Models => self
                .filtered_models()
                .into_iter()
                .map(|model| model.name.clone())
                .collect(),
            _ => vec![],
        }
    }

    fn filtered_models(&self) -> Vec<&Model> {
        let query = self.search.to_lowercase();
        self.models
            .iter()
            .filter(|model| {
                model.name.to_lowercase().contains(&query)
                    || model.id.to_lowercase().contains(&query)
            })
            .collect()
    }

    fn clear_error(&mut self) {
        self.error = None;
        self.error_expanded = false;
        self.error_scroll = 0;
    }

    fn search_changed(&mut self) {
        self.selected = 0;
        self.visible = false;
    }
}

impl App {
    pub fn awaiting_login(&mut self) {
        self.phase = Phase::Setup;
        self.hint = "Use /login to connect a model provider".into();
        self.sync_slash();
    }

    fn login_request(&mut self, operation: Operation, pending: Pending) -> Action {
        self.login_request_id = self.login_request_id.wrapping_add(1);
        let id = self.login_request_id;
        let panel = self.login.as_mut().expect("login panel");
        panel.pending = Some((id, pending));
        panel.step = Step::Waiting;
        panel.visible = false;
        panel.clear_error();
        if matches!(pending, Pending::Key | Pending::Start | Pending::Models) {
            panel.models.clear();
            panel.search.clear();
            panel.browser_notice = None;
            panel.link_scroll = 0;
        }
        Action::Login(Request { id, operation })
    }

    pub fn login_command(&mut self, args: &str) -> Action {
        if !args.is_empty() {
            self.hint = "Usage: /login".into();
            return Action::None;
        }
        if !self.login_supported
            || !matches!(self.phase, Phase::Ready | Phase::Setup)
            || self.busy()
            || self.has_pending_inputs()
            || self.pending_setting.is_some()
        {
            self.hint = "Finish the current operation before logging in; draft kept".into();
            return Action::None;
        }
        self.login = Some(Panel::new());
        self.picker = None;
        self.history_picker = None;
        self.dialog = None;
        self.selection = None;
        self.slash.dismiss(self.editor.text());
        self.login_request(Operation::Methods, Pending::Methods)
    }

    pub fn login_paste(&mut self, text: &str) {
        let Some(panel) = self.login.as_mut() else {
            return;
        };
        if panel.error_expanded || panel.pending.is_some() {
            return;
        }
        if panel.step == Step::Models && !panel.models.is_empty() && !panel.error_expanded {
            let value: String = clean(text).chars().filter(|c| !c.is_control()).collect();
            if panel.search.len() + value.len() <= 512 {
                panel.search.push_str(&value);
                panel.search_changed();
            }
            return;
        }
        if panel.step != Step::Key {
            return;
        }
        let value = text.trim();
        if value.chars().any(|c| c.is_control() || c.is_whitespace())
            || panel.key.len() + value.len() > 8192
        {
            panel.error = Some("Enter a single API key, at most 8 KiB".into());
            return;
        }
        panel.key.push_str(value);
        panel.clear_error();
        panel.visible = false;
    }

    pub fn login_key(&mut self, key: KeyEvent) -> Action {
        let panel = self.login.as_mut().expect("login panel");
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('d') {
            return Action::Quit;
        }
        if panel.error.is_some() && panel.pending.is_none() && key.code == KeyCode::Tab {
            panel.error_expanded = !panel.error_expanded;
            panel.error_scroll = 0;
            panel.visible = false;
            return Action::None;
        }
        if panel.error_expanded {
            match key.code {
                KeyCode::Esc => panel.error_expanded = false,
                KeyCode::Up => panel.error_scroll = panel.error_scroll.saturating_sub(1),
                KeyCode::Down => panel.error_scroll = panel.error_scroll.saturating_add(1),
                KeyCode::PageUp => panel.error_scroll = panel.error_scroll.saturating_sub(8),
                KeyCode::PageDown => panel.error_scroll = panel.error_scroll.saturating_add(8),
                KeyCode::Home => panel.error_scroll = 0,
                KeyCode::End => panel.error_scroll = usize::MAX,
                _ => {}
            }
            panel.visible = false;
            return Action::None;
        }
        if key.code == KeyCode::Esc
            || key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c')
        {
            if matches!(panel.pending, Some((_, Pending::Key | Pending::Select))) {
                return Action::None;
            }
            let attempt = panel.attempt.clone();
            let cancel = panel.pending.is_some() || panel.step == Step::Providers;
            let close = panel.step == Step::Providers
                || matches!(panel.pending, Some((_, Pending::Methods)));
            panel.key.clear();
            panel.pending = None;
            panel.attempt = None;
            panel.url = None;
            panel.browser_notice = None;
            panel.link_scroll = 0;
            panel.clear_error();
            panel.visible = false;
            if close {
                self.login = None;
                self.hint = "Login closed; draft kept".into();
            } else if panel.step == Step::Methods {
                panel.step = Step::Providers;
                panel.selected = panel.provider;
            } else {
                panel.step = Step::Methods;
                panel.selected = panel.method;
            }
            self.login_open_url = None;
            self.login_request_id = self.login_request_id.wrapping_add(1);
            return if cancel {
                Action::Login(Request {
                    id: self.login_request_id,
                    operation: Operation::Cancel { attempt },
                })
            } else {
                Action::None
            };
        }
        if panel.step == Step::Waiting
            && key.modifiers.is_empty()
            && key.kind == KeyEventKind::Press
        {
            if let Some(url) = &panel.url {
                match key.code {
                    KeyCode::Char('o') => {
                        panel.browser_notice = None;
                        self.login_open_url = Some(url.clone());
                    }
                    KeyCode::Char('c') => self.copy_request = Some(url.clone()),
                    KeyCode::Up => panel.link_scroll = panel.link_scroll.saturating_sub(1),
                    KeyCode::Down => panel.link_scroll = panel.link_scroll.saturating_add(1),
                    KeyCode::PageUp => panel.link_scroll = panel.link_scroll.saturating_sub(8),
                    KeyCode::PageDown => panel.link_scroll = panel.link_scroll.saturating_add(8),
                    KeyCode::Home => panel.link_scroll = 0,
                    KeyCode::End => panel.link_scroll = usize::MAX,
                    _ => {}
                }
            }
        }
        if panel.pending.is_some() {
            return Action::None;
        }
        if panel.step == Step::Models && !panel.models.is_empty() {
            let previous = panel.search.clone();
            match key.code {
                KeyCode::Backspace => {
                    panel.search.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    panel.search.clear();
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                        && panel.search.len() + c.len_utf8() <= 512 =>
                {
                    panel.search.push(c);
                }
                _ => {}
            }
            if panel.search != previous {
                panel.search_changed();
            }
        }
        if panel.step == Step::Key {
            match key.code {
                KeyCode::Backspace => {
                    panel.key.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    panel.key.clear()
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                        && !c.is_whitespace()
                        && panel.key.len() + c.len_utf8() <= 8192 =>
                {
                    panel.key.push(c);
                }
                _ => {}
            }
        } else {
            let count = panel.labels().len();
            if count > 0 {
                let previous = panel.selected;
                match key.code {
                    KeyCode::Up => panel.selected = (panel.selected + count - 1) % count,
                    KeyCode::Down => panel.selected = (panel.selected + 1) % count,
                    KeyCode::Home => panel.selected = 0,
                    KeyCode::End => panel.selected = count - 1,
                    _ => {}
                }
                if previous != panel.selected {
                    panel.visible = false;
                }
            }
        }
        if key.code != KeyCode::Enter
            || !key.modifiers.is_empty()
            || key.kind != KeyEventKind::Press
            || !panel.visible
        {
            return Action::None;
        }
        match panel.step {
            Step::Providers => {
                if panel.providers.is_empty() {
                    return self.login_request(Operation::Methods, Pending::Methods);
                }
                panel.provider = panel.selected;
                panel.method = 0;
                panel.selected = 0;
                panel.step = Step::Methods;
                panel.visible = false;
                panel.error = None;
                Action::None
            }
            Step::Methods => {
                panel.method = panel.selected;
                let provider = panel.provider().id.clone();
                match panel.provider().methods[panel.selected].id.as_str() {
                    "api_key" => {
                        panel.step = Step::Key;
                        panel.visible = false;
                        panel.error = None;
                        Action::None
                    }
                    "oauth" => self.login_request(Operation::Start { provider }, Pending::Start),
                    _ => Action::None,
                }
            }
            Step::Key => {
                if panel.key.is_empty() {
                    return Action::None;
                }
                let provider = panel.provider().id.clone();
                let key = std::mem::take(&mut panel.key);
                self.login_request(Operation::ApiKey { provider, key }, Pending::Key)
            }
            Step::Models => {
                let provider = panel.provider().id.clone();
                if panel.models.is_empty() {
                    return self.login_request(Operation::Models { provider }, Pending::Models);
                }
                let Some(model) = panel.filtered_models().get(panel.selected).copied() else {
                    return Action::None;
                };
                let model = model.id.clone();
                self.login_request(Operation::Select { provider, model }, Pending::Select)
            }
            Step::Waiting => Action::None,
        }
    }

    pub fn login_browser_finished(&mut self, request: u64, result: Result<(), String>) {
        let Some(panel) = self.login.as_mut() else {
            return;
        };
        if panel.pending != Some((request, Pending::Wait)) || panel.url.is_none() {
            return;
        }
        panel.browser_notice = result.err();
        panel.link_scroll = 0;
    }

    pub fn login_reply(&mut self, request: u64, result: Result<Value, String>) -> Action {
        let Some(panel) = self.login.as_mut() else {
            return Action::None;
        };
        let Some((expected, pending)) = panel.pending else {
            return Action::None;
        };
        if expected != request {
            return Action::None;
        }
        panel.pending = None;
        let result = result.and_then(|value| {
            match pending {
                Pending::Methods => {
                    let providers = value["providers"]
                        .as_array()
                        .ok_or("Invalid login providers")?;
                    panel.providers = providers
                        .iter()
                        .filter_map(|provider| {
                            let id = provider["id"].as_str()?.to_string();
                            let methods = provider["methods"]
                                .as_array()?
                                .iter()
                                .filter_map(|method| {
                                    let id = method["id"].as_str()?;
                                    if !matches!(id, "api_key" | "oauth") {
                                        return None;
                                    }
                                    Some(Method {
                                        id: id.into(),
                                        name: label(method["name"].as_str().unwrap_or(id)),
                                    })
                                })
                                .collect::<Vec<_>>();
                            if id.is_empty() || methods.is_empty() {
                                return None;
                            }
                            Some(Provider {
                                name: label(provider["name"].as_str().unwrap_or(&id)),
                                id,
                                methods,
                            })
                        })
                        .collect();
                    if panel.providers.is_empty() {
                        return Err("No supported login methods available".into());
                    }
                    panel.selected = 0;
                    panel.step = Step::Providers;
                }
                Pending::Start => {
                    let attempt = value["attemptId"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .ok_or("Missing login attempt")?;
                    let url = value["url"]
                        .as_str()
                        .filter(|url| {
                            url.starts_with("https://") && !url.chars().any(char::is_control)
                        })
                        .ok_or("Invalid authorization URL")?;
                    panel.attempt = Some(attempt.into());
                    panel.url = Some(url.into());
                    self.login_open_url = Some(url.into());
                }
                Pending::Models => {
                    let models = value["models"].as_array().ok_or("Invalid model list")?;
                    panel.models = models
                        .iter()
                        .filter_map(|model| {
                            let id = model["id"]
                                .as_str()
                                .filter(|id| !id.is_empty())?
                                .to_string();
                            Some(Model {
                                name: label(
                                    model["name"]
                                        .as_str()
                                        .filter(|name| !name.is_empty())
                                        .unwrap_or(&id),
                                ),
                                id,
                            })
                        })
                        .collect();
                    panel.selected = 0;
                    panel.search.clear();
                    panel.step = Step::Models;
                    if panel.models.is_empty() {
                        return Err("No models are available; retry loading the list".into());
                    }
                }
                _ => {}
            }
            Ok(())
        });
        if let Err(error) = result {
            panel.error = Some(clean(&error).chars().take(8192).collect());
            panel.error_expanded = false;
            panel.error_scroll = 0;
            panel.visible = false;
            panel.step = match pending {
                Pending::Methods => Step::Providers,
                Pending::Key => Step::Key,
                Pending::Start | Pending::Wait => Step::Methods,
                Pending::Models | Pending::Select => Step::Models,
            };
            if matches!(pending, Pending::Models | Pending::Select) {
                panel.selected = 0;
            }
            if pending == Pending::Select {
                panel.models.clear();
                panel.search.clear();
            }
            if pending == Pending::Wait {
                panel.attempt = None;
                panel.url = None;
            }
            return Action::None;
        }
        match pending {
            Pending::Start => {
                let attempt = panel.attempt.clone().expect("validated attempt");
                self.login_request(Operation::Wait { attempt }, Pending::Wait)
            }
            Pending::Key | Pending::Wait => {
                panel.attempt = None;
                panel.url = None;
                let provider = panel.provider().id.clone();
                self.login_request(Operation::Models { provider }, Pending::Models)
            }
            Pending::Select => {
                self.login = None;
                self.login_open_url = None;
                if self.editor.text().trim() == "/login" {
                    self.clear_editor();
                }
                self.hint = "Model connected · /model to switch".into();
                Action::None
            }
            _ => Action::None,
        }
    }
}

fn label(value: &str) -> String {
    clean(value).replace('\n', " ").chars().take(1024).collect()
}

fn model_rows(
    labels: &[String],
    selected: usize,
    width: u16,
) -> (Vec<Line<'static>>, std::ops::Range<usize>) {
    let theme = Theme::current();
    let mut rows = Vec::new();
    let mut selected_rows = 0..0;
    for (index, label) in labels.iter().enumerate() {
        let active = index == selected;
        let style = if active {
            theme.primary().bg(theme.bg_light)
        } else {
            theme.muted()
        };
        let start = rows.len();
        for (row, mut line) in text::plain(label, width.saturating_sub(3).max(1) as usize, style)
            .into_iter()
            .enumerate()
        {
            line.spans.insert(
                0,
                Span::styled(if active && row == 0 { "› " } else { "  " }, style),
            );
            line.style = style;
            rows.push(line);
        }
        if active {
            selected_rows = start..rows.len();
        }
    }
    (rows, selected_rows)
}

pub(crate) fn draw(frame: &mut Frame<'_>, app: &mut App, layout: &AgentViewLayout) {
    let panel = app.login.as_mut().expect("login panel");
    panel.visible = false;
    let theme = Theme::current();
    let labels = panel.labels();
    let title = match panel.step {
        Step::Providers | Step::Waiting => "Login".into(),
        Step::Methods => format!("{} · Sign in", panel.provider().name),
        Step::Key => format!("{} API Key", panel.provider().name),
        Step::Models => "Select model".into(),
    };
    let panel_width = if panel.error.is_some() || panel.url.is_some() {
        crate::popup::width(layout)
    } else {
        (labels
            .iter()
            .map(|label| label.width() + 8)
            .chain([title.width() + 4])
            .max()
            .unwrap_or(44)
            .clamp(44, 76) as u16)
            .min(crate::popup::width(layout))
    };
    let width = panel_width.saturating_sub(4);
    let error_lines = panel
        .error
        .as_deref()
        .map(|error| text::plain(error, width.max(1) as usize, theme.primary()))
        .unwrap_or_default();
    if panel.error_expanded {
        let area = crate::popup::above_prompt(
            layout,
            panel_width,
            (error_lines.len().min(u16::MAX as usize) as u16).saturating_add(3),
        );
        let body = panels::panel(frame.buffer_mut(), area, "Login error");
        let content = Rect {
            height: body.height.saturating_sub(1),
            ..body
        };
        app.popups.push(crate::popup::Region {
            kind: crate::popup::Kind::Login,
            area,
            content,
        });
        panel.error_scroll = panel
            .error_scroll
            .min(error_lines.len().saturating_sub(content.height as usize));
        frame.render_widget(
            Paragraph::new(
                error_lines
                    .into_iter()
                    .skip(panel.error_scroll)
                    .collect::<Vec<_>>(),
            ),
            content,
        );
        crate::popup::footer(
            frame.buffer_mut(),
            body,
            "↑↓ scroll · PgUp/PgDn · Tab/Esc back",
            "↑↓ scroll · Esc back",
        );
        return;
    }
    let (model_lines, selected_rows) = if panel.step == Step::Models {
        model_rows(&labels, panel.selected, width)
    } else {
        (vec![], 0..0)
    };
    let selected_height = if panel.step == Step::Models {
        selected_rows.len().max(1).min(u16::MAX as usize) as u16
    } else {
        labels.get(panel.selected).map_or(1, |label| {
            panels::permission_options_height(std::slice::from_ref(label), width)
        })
    };
    let searching = panel.step == Step::Models && !panel.models.is_empty();
    let waiting = if panel.url.is_some() {
        "Complete sign-in in your browser."
    } else {
        match panel.pending.map(|(_, pending)| pending) {
            Some(Pending::Models) => "Loading models…",
            Some(Pending::Select) => "Connecting model…",
            Some(Pending::Key) => "Saving credential…",
            Some(Pending::Start) => "Opening sign-in…",
            _ => "Loading providers…",
        }
    };
    // Leave the scrollbar its own column so every URL character stays visible.
    let link_width = width.saturating_sub(u16::from(panel.url.is_some())).max(1) as usize;
    let mut waiting_lines = text::plain(
        panel.browser_notice.as_deref().unwrap_or(waiting),
        link_width,
        theme.primary(),
    );
    if let Some(url) = &panel.url {
        waiting_lines.push(Line::default());
        waiting_lines.extend(text::plain(url, link_width, theme.primary()));
    }
    let rows = match panel.step {
        Step::Key => 1,
        Step::Waiting => waiting_lines.len().min(u16::MAX as usize) as u16,
        Step::Models => (model_lines.len().clamp(1, 8) as u16).max(selected_height),
        _ if labels.is_empty() => 1,
        _ => panels::permission_options_height(&labels, width)
            .min(8)
            .max(selected_height),
    };
    let error_height = (error_lines.len() as u16).min(3);
    let height = rows
        .saturating_add(u16::from(searching))
        .saturating_add(if error_height > 0 {
            error_height + 1
        } else {
            0
        })
        .saturating_add(3);
    let area = crate::popup::above_prompt(layout, panel_width, height);
    let body = panels::panel(frame.buffer_mut(), area, &title);
    app.popups.push(crate::popup::Region {
        kind: crate::popup::Kind::Login,
        area,
        content: body,
    });
    if body.width < 16 || body.height < 2 {
        frame.render_widget(Paragraph::new("Enlarge window"), body);
        return;
    }
    let mut content = Rect {
        height: body.height.saturating_sub(1),
        ..body
    };
    if error_height > 0 {
        let keep = selected_height.saturating_add(u16::from(searching));
        let shown = error_height.min(content.height.saturating_sub(keep + 1));
        if shown > 0 {
            frame.render_widget(
                Paragraph::new(error_lines),
                Rect {
                    height: shown,
                    ..content
                },
            );
            content.y += shown + 1;
            content.height = content.height.saturating_sub(shown + 1);
        }
    }
    if searching && content.height > 0 {
        let mut query = panel.search.clone();
        let query_width = content.width.saturating_sub(8) as usize;
        let cropped = query.width() > query_width;
        while query.width() > query_width.saturating_sub(usize::from(cropped)) {
            query.remove(0);
        }
        let search = format!("Search: {}{query}", if cropped { "…" } else { "" });
        frame.render_widget(
            Paragraph::new(search.as_str()).style(theme.primary().bg(theme.bg_light)),
            Rect {
                height: 1,
                ..content
            },
        );
        if content.width > 8 {
            frame.set_cursor_position((
                content.x + (search.width() as u16).min(content.width - 1),
                content.y,
            ));
        }
        content.y += 1;
        content.height = content.height.saturating_sub(1);
    }
    match panel.step {
        Step::Key => {
            let mask = "•".repeat(panel.key.chars().count().min(content.width as usize));
            frame.render_widget(Paragraph::new(mask), content);
            panel.visible = !content.is_empty();
            if panel.visible {
                frame.set_cursor_position((
                    content.x
                        + (panel.key.chars().count() as u16).min(content.width.saturating_sub(1)),
                    content.y,
                ));
            }
        }
        Step::Waiting => {
            panel.link_scroll = panel
                .link_scroll
                .min(waiting_lines.len().saturating_sub(content.height as usize));
            frame.render_widget(
                Paragraph::new(
                    waiting_lines
                        .iter()
                        .skip(panel.link_scroll)
                        .cloned()
                        .collect::<Vec<_>>(),
                ),
                content,
            );
            if waiting_lines.len() > content.height as usize {
                panels::scrollbar(
                    frame.buffer_mut(),
                    content,
                    waiting_lines.len(),
                    panel.link_scroll,
                );
            }
        }
        Step::Models if labels.is_empty() => {
            frame.render_widget(
                Paragraph::new("No matching models").style(theme.muted()),
                content,
            );
        }
        Step::Models => {
            let height = content.height as usize;
            let mut scroll = selected_rows
                .start
                .saturating_sub(height / 3)
                .min(model_lines.len().saturating_sub(height));
            if selected_rows.end > scroll + height {
                scroll = if selected_rows.len() <= height {
                    selected_rows.end.saturating_sub(height)
                } else {
                    selected_rows.start
                };
            }
            for (row, line) in model_lines.iter().skip(scroll).take(height).enumerate() {
                let area = Rect::new(content.x, content.y + row as u16, content.width, 1);
                frame.buffer_mut().set_style(area, line.style);
                frame
                    .buffer_mut()
                    .set_line(area.x, area.y, line, area.width);
            }
            if model_lines.len() > height {
                panels::scrollbar(frame.buffer_mut(), content, model_lines.len(), scroll);
            }
            panel.visible = height > 0 && selected_rows.len() <= height;
        }
        _ => {
            panel.visible = !content.is_empty() && content.height >= selected_height;
            panels::permission_options(frame.buffer_mut(), content, &labels, panel.selected);
        }
    }
    let (full, compact) = if matches!(panel.pending, Some((_, Pending::Key | Pending::Select))) {
        ("Waiting for confirmation…", "Waiting…")
    } else if panel.step == Step::Waiting && panel.url.is_some() {
        (
            "o open · c copy link · ↑↓ scroll · Esc back",
            "o open c copy ↑↓ Esc",
        )
    } else if panel.step == Step::Waiting {
        ("Esc cancels", "Esc cancels")
    } else if panel.error.is_some() && panel.step == Step::Providers {
        (
            "↑↓ select · Enter confirm · Tab error · Esc close",
            "↵ · Tab error · Esc",
        )
    } else if panel.error.is_some() && panel.step == Step::Key {
        ("Enter saves · Tab error · Esc back", "↵ · Tab error · Esc")
    } else if panel.error.is_some() {
        (
            "↑↓ select · Enter confirm · Tab error · Esc back",
            "↵ · Tab error · Esc",
        )
    } else if panel.step == Step::Key {
        (
            "Enter saves · Ctrl+U clears · Esc back",
            "↵ save · Esc back",
        )
    } else if panel.step == Step::Providers {
        (
            "↑↓ select · Enter confirm · Esc close",
            "↑↓ · ↵ · Esc close",
        )
    } else {
        ("↑↓ select · Enter confirm · Esc back", "↑↓ · ↵ · Esc back")
    };
    crate::popup::footer(frame.buffer_mut(), body, full, compact);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    fn render(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| crate::view::draw(frame, app))
            .unwrap();
        let mut screen = String::new();
        for row in terminal.backend().buffer().content().chunks(width as usize) {
            let mut column = 0;
            while column < row.len() {
                let symbol = row[column].symbol();
                screen.push_str(symbol);
                column += symbol.width().max(1);
            }
        }
        screen
    }

    fn key(app: &mut App, code: KeyCode) -> Action {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn request(action: Action) -> Request {
        match action {
            Action::Login(request) => request,
            other => panic!("expected login, got {other:?}"),
        }
    }

    fn start(app: &mut App) {
        app.login_supported = true;
        let request = request(app.login_command(""));
        assert_eq!(request.operation.params(), json!({"action":"methods"}));
        assert_eq!(
            app.login_reply(
                request.id,
                Ok(json!({"providers":[{
                    "id":"openai", "name":"OpenAI", "methods":[
                        {"id":"api_key","name":"API Key"}, {"id":"oauth","name":"OAuth (ChatGPT)"}
                    ]
                }]}))
            ),
            Action::None
        );
        assert!(render(app, 80, 24).contains("OpenAI"));
        assert_eq!(key(app, KeyCode::Enter), Action::None);
        assert!(render(app, 80, 24).contains("OAuth (ChatGPT)"));
    }

    #[test]
    fn first_login_keeps_drafts_and_secrets_out_of_chat_and_debug_output() {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        app.paste("Unsent task");
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        assert_eq!(app.editor.text(), "Unsent task");
        start(&mut app);
        key(&mut app, KeyCode::Enter);
        let secret = "sk-test-never-display-this";
        app.paste(secret);
        let screen = render(&mut app, 80, 24);
        assert!(!screen.contains(secret));
        assert!(screen.contains("••••"));
        assert_eq!(app.editor.text(), "Unsent task");
        assert!(app.entries.is_empty());
        render(&mut app, 20, 6);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        render(&mut app, 80, 24);
        assert_eq!(
            app.key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                KeyEventKind::Repeat
            )),
            Action::None
        );
        let action = key(&mut app, KeyCode::Enter);
        assert!(!format!("{action:?}").contains(secret));
        let request = request(action);
        assert_eq!(request.operation.params()["key"], secret);
        assert!(app.login.as_ref().unwrap().key.is_empty());
        assert!(app.entries.is_empty());
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.editor.text(), "Unsent task");
    }

    #[test]
    fn a_saved_credential_survives_model_list_failure_and_selection_keeps_history() {
        let mut app = App::new("/workspace".into());
        app.new_session("existing".into(), "old".into());
        app.push(crate::state::Entry::Assistant("Prior answer".into()));
        app.paste("draft");
        start(&mut app);
        key(&mut app, KeyCode::Enter);
        app.paste("sk-test-key");
        render(&mut app, 80, 24);
        let saved = request(key(&mut app, KeyCode::Enter));
        let models = request(app.login_reply(saved.id, Ok(json!({}))));
        assert!(matches!(models.operation, Operation::Models { .. }));
        app.login_reply(models.id, Err("Network temporarily unavailable".into()));
        assert!(render(&mut app, 80, 24).contains("Retry loading models"));
        let retry = request(key(&mut app, KeyCode::Enter));
        assert!(matches!(retry.operation, Operation::Models { .. }));
        app.login_reply(
            retry.id,
            Ok(json!({"models":[{"id":"model-a","name":"Model A"}]})),
        );
        render(&mut app, 80, 24);
        let select = request(key(&mut app, KeyCode::Enter));
        assert_eq!(
            select.operation.params(),
            json!({"action":"select","provider":"openai","model":"model-a"})
        );
        assert_eq!(key(&mut app, KeyCode::Esc), Action::None);
        assert!(app.login.is_some());
        app.login_reply(select.id, Ok(json!({})));
        assert!(app.login.is_none());
        assert_eq!(app.session_id, "existing");
        assert_eq!(app.entries.len(), 1);
        assert_eq!(app.editor.text(), "draft");
    }

    #[test]
    fn oauth_model_list_failure_can_retry_with_enter() {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        start(&mut app);
        key(&mut app, KeyCode::Down);
        render(&mut app, 80, 24);
        let begin = request(key(&mut app, KeyCode::Enter));
        let wait = request(app.login_reply(
            begin.id,
            Ok(json!({"attemptId":"oauth","url":"https://auth.openai.com/sign-in"})),
        ));
        let models = request(app.login_reply(wait.id, Ok(json!({}))));
        app.login_reply(models.id, Err("Network temporarily unavailable".into()));
        assert!(render(&mut app, 80, 24).contains("Retry loading models"));
        let retry = request(key(&mut app, KeyCode::Enter));
        assert!(matches!(retry.operation, Operation::Models { .. }));
    }

    #[test]
    fn changed_login_can_reload_models_without_authenticating_again() {
        let mut app = App::new("/workspace".into());
        app.new_session("existing".into(), "old-model".into());
        app.push(crate::state::Entry::Assistant("Prior answer".into()));
        app.paste("draft");
        start(&mut app);
        key(&mut app, KeyCode::Enter);
        app.paste("sk-test-key");
        render(&mut app, 80, 24);
        let saved = request(key(&mut app, KeyCode::Enter));
        let models = request(app.login_reply(saved.id, Ok(json!({}))));
        app.login_reply(
            models.id,
            Ok(json!({"models":[
                {"id":"model-a","name":"Model A"},
                {"id":"model-b","name":"Model B"}
            ]})),
        );
        key(&mut app, KeyCode::Down);
        render(&mut app, 80, 24);
        let select = request(key(&mut app, KeyCode::Enter));
        app.login_reply(
            select.id,
            Err("The OpenAI login changed; reload the model list".into()),
        );
        let screen = render(&mut app, 80, 24);
        assert!(screen.contains("The OpenAI login changed"));
        assert!(screen.contains("Retry loading models"));
        assert!(!screen.contains("Model A") && !screen.contains("Model B"));
        let retry = request(key(&mut app, KeyCode::Enter));
        assert_eq!(
            retry.operation.params(),
            json!({"action":"models","provider":"openai"})
        );
        assert_eq!(app.session_id, "existing");
        assert_eq!(app.entries.len(), 1);
        assert_eq!(app.editor.text(), "draft");
    }

    #[test]
    fn oauth_cancel_ignores_old_start_and_wait_results() {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        start(&mut app);
        key(&mut app, KeyCode::Down);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        render(&mut app, 80, 24);
        let old = request(key(&mut app, KeyCode::Enter));
        let cancel = request(key(&mut app, KeyCode::Esc));
        assert_eq!(cancel.operation.params(), json!({"action":"cancel"}));
        assert_eq!(
            app.login_reply(
                old.id,
                Ok(json!({"attemptId":"old","url":"https://auth.openai.com/old"}))
            ),
            Action::None
        );
        assert!(app.login_open_url.is_none());
        start(&mut app);
        key(&mut app, KeyCode::Down);
        render(&mut app, 80, 24);
        let begin = request(key(&mut app, KeyCode::Enter));
        let wait = request(app.login_reply(
            begin.id,
            Ok(json!({"attemptId":"new","url":"https://auth.openai.com/sign-in"})),
        ));
        assert_eq!(
            wait.operation.params(),
            json!({"action":"oauth_wait","attemptId":"new"})
        );
        assert_eq!(
            app.login_open_url.as_deref(),
            Some("https://auth.openai.com/sign-in")
        );
        let cancel = request(key(&mut app, KeyCode::Esc));
        assert_eq!(
            cancel.operation.params(),
            json!({"action":"cancel","attemptId":"new"})
        );
        app.login_reply(wait.id, Ok(json!({})));
        assert!(matches!(app.login.as_ref().unwrap().step, Step::Methods));
        assert!(app.login_open_url.is_none());
        assert_eq!(app.phase, Phase::Setup);
    }

    #[test]
    fn escape_steps_back_without_losing_drafts_or_retaining_keys() {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        app.paste("Main task draft");
        start(&mut app);
        key(&mut app, KeyCode::Enter);
        app.paste("sk-private-fixture");
        assert_eq!(key(&mut app, KeyCode::Esc), Action::None);
        let panel = app.login.as_ref().unwrap();
        assert!(matches!(panel.step, Step::Methods));
        assert!(panel.key.is_empty());
        assert_eq!(key(&mut app, KeyCode::Esc), Action::None);
        assert!(matches!(app.login.as_ref().unwrap().step, Step::Providers));
        let close = request(key(&mut app, KeyCode::Esc));
        assert!(matches!(close.operation, Operation::Cancel { .. }));
        assert!(app.login.is_none());
        assert_eq!(app.editor.text(), "Main task draft");
        assert!(app.entries.is_empty());
    }

    #[test]
    fn oauth_link_is_visible_and_copyable_without_entering_conversation_history() {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        start(&mut app);
        key(&mut app, KeyCode::Down);
        render(&mut app, 80, 24);
        let begin = request(key(&mut app, KeyCode::Enter));
        let url = "https://auth.openai.com/oauth/authorize?state=private-fixture";
        let wait = request(app.login_reply(begin.id, Ok(json!({"attemptId":"oauth","url":url}))));
        assert_eq!(app.login_open_url.take().as_deref(), Some(url));
        let screen = render(&mut app, 80, 24);
        assert!(screen.contains(url));
        assert!(screen.contains("c copy link"));
        assert!(app.entries.is_empty());
        key(&mut app, KeyCode::Char('o'));
        assert_eq!(app.login_open_url.take().as_deref(), Some(url));
        key(&mut app, KeyCode::Char('c'));
        assert_eq!(app.copy_request.take().as_deref(), Some(url));
        let cancel = request(key(&mut app, KeyCode::Esc));
        assert_eq!(
            cancel.operation.params(),
            json!({"action":"cancel","attemptId":"oauth"})
        );
        assert!(matches!(app.login.as_ref().unwrap().step, Step::Methods));
        app.login_reply(wait.id, Ok(json!({})));
        app.login_reply(cancel.id, Ok(json!({})));
        assert!(matches!(app.login.as_ref().unwrap().step, Step::Methods));
        assert!(app.login_open_url.is_none());
    }

    #[test]
    fn long_oauth_links_can_be_scrolled_and_copied_on_small_terminals() {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        start(&mut app);
        key(&mut app, KeyCode::Down);
        render(&mut app, 80, 24);
        let begin = request(key(&mut app, KeyCode::Enter));
        let url = format!(
            "https://auth.openai.com/oauth/authorize?state={}&end=visible",
            "a".repeat(600)
        );
        let wait = request(app.login_reply(begin.id, Ok(json!({"attemptId":"oauth","url":url}))));
        app.login_browser_finished(wait.id, Err("Open this link in your local browser.".into()));
        for (width, height) in [(80, 24), (40, 12), (24, 8)] {
            key(&mut app, KeyCode::Home);
            let first = render(&mut app, width, height);
            assert!(first.contains("Open this link"), "{first}");
            key(&mut app, KeyCode::End);
            let last = render(&mut app, width, height);
            let joined: String = last
                .chars()
                .filter(|c| !c.is_whitespace() && !matches!(c, '│' | '┃'))
                .collect();
            assert!(joined.contains("end=visible"), "{last}");
            key(&mut app, KeyCode::Char('c'));
            assert_eq!(app.copy_request.take().as_deref(), Some(url.as_str()));
        }
        assert!(app.entries.is_empty());
        let models = request(app.login_reply(wait.id, Ok(json!({}))));
        app.login_browser_finished(wait.id, Err("late failure".into()));
        assert!(app.login.as_ref().unwrap().url.is_none());
        assert!(app.login.as_ref().unwrap().browser_notice.is_none());
        assert_eq!(models.operation.name(), "models");
    }

    #[test]
    fn browser_failure_keeps_login_pending_and_late_results_do_not_change_a_new_attempt() {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        start(&mut app);
        key(&mut app, KeyCode::Down);
        render(&mut app, 80, 24);
        let begin = request(key(&mut app, KeyCode::Enter));
        let old = request(app.login_reply(
            begin.id,
            Ok(json!({"attemptId":"old","url":"https://auth.openai.com/old"})),
        ));
        app.login_browser_finished(
            old.id,
            Err("No browser launcher is available. Open the link manually.".into()),
        );
        assert!(render(&mut app, 80, 24).contains("No browser launcher"));
        assert!(app.login.as_ref().unwrap().pending == Some((old.id, Pending::Wait)));
        key(&mut app, KeyCode::Esc);
        render(&mut app, 80, 24);
        let begin = request(key(&mut app, KeyCode::Enter));
        let current = request(app.login_reply(
            begin.id,
            Ok(json!({"attemptId":"new","url":"https://auth.openai.com/new"})),
        ));
        app.login_browser_finished(old.id, Err("stale browser failure".into()));
        assert!(app.login.as_ref().unwrap().browser_notice.is_none());
        app.login_browser_finished(
            current.id,
            Err("Open this link in your local browser.".into()),
        );
        let screen = render(&mut app, 80, 24);
        assert!(screen.contains("local browser"));
        assert!(screen.contains("https://auth.openai.com/new"));
        assert!(!screen.contains("stale browser failure"));
        assert!(app.entries.is_empty());
    }

    fn choosing_models() -> App {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        app.paste("Main task draft");
        start(&mut app);
        key(&mut app, KeyCode::Enter);
        app.paste("sk-test-key");
        render(&mut app, 80, 24);
        let save = request(key(&mut app, KeyCode::Enter));
        assert_eq!(key(&mut app, KeyCode::Esc), Action::None);
        let models = request(app.login_reply(save.id, Ok(json!({}))));
        app.login_reply(
            models.id,
            Ok(json!({"models":[
                {"id":"model-alpha","name":"Alpha"},
                {"id":"model-code","name":"Code Assistant"},
                {"id":"model-fast","name":"Fast"}
            ]})),
        );
        app
    }

    #[test]
    fn model_search_matches_names_and_ids_and_requires_a_fresh_paint() {
        let mut app = choosing_models();
        let screen = render(&mut app, 80, 24);
        assert!(screen.contains("› Alpha"));
        assert!(!screen.contains("› 1 Alpha"));
        app.paste("MODEL-CODE");
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        let screen = render(&mut app, 40, 12);
        assert!(screen.contains("Code Assistant"));
        assert!(!screen.contains("› 1 Alpha"));
        assert_eq!(app.editor.text(), "Main task draft");
        let selected = request(key(&mut app, KeyCode::Enter));
        assert_eq!(selected.operation.params()["model"], "model-code");

        let mut app = choosing_models();
        app.paste("missing");
        assert!(render(&mut app, 80, 24).contains("No matching models"));
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        app.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        app.paste("Assistant");
        render(&mut app, 80, 24);
        assert_eq!(
            request(key(&mut app, KeyCode::Enter)).operation.params()["model"],
            "model-code"
        );
        assert_eq!(app.editor.text(), "Main task draft");
        assert!(app.entries.is_empty());
    }

    #[test]
    fn long_search_keeps_new_input_visible_and_digits_are_search_text() {
        let mut app = choosing_models();
        app.paste("abcdefghijklmnopqrstuvwxyz-12345");
        key(&mut app, KeyCode::Char('2'));
        app.paste("终末");
        let screen = render(&mut app, 40, 12);
        assert!(screen.contains("123452终末"));
        assert!(!screen.contains("abcdefghijklmnopqrstuvwxyz"));
        assert!(screen.contains("No matching models"));
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        assert_eq!(app.editor.text(), "Main task draft");
    }

    #[test]
    fn new_authentication_discards_the_previous_accounts_model_catalog() {
        let mut app = choosing_models();
        assert_eq!(key(&mut app, KeyCode::Esc), Action::None);
        render(&mut app, 80, 24);
        key(&mut app, KeyCode::Enter);
        app.paste("sk-next-account");
        render(&mut app, 80, 24);
        let save = request(key(&mut app, KeyCode::Enter));
        let models = request(app.login_reply(save.id, Ok(json!({}))));
        app.login_reply(models.id, Err("Catalog temporarily unavailable".into()));
        let screen = render(&mut app, 80, 24);
        assert!(!screen.contains("Code Assistant") && !screen.contains("Alpha"));
        assert!(screen.contains("Retry loading models"));
        assert!(matches!(
            request(key(&mut app, KeyCode::Enter)).operation,
            Operation::Models { .. }
        ));
        assert_eq!(app.editor.text(), "Main task draft");
    }

    #[test]
    fn pasted_input_does_not_edit_a_key_under_error_details() {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        start(&mut app);
        key(&mut app, KeyCode::Enter);
        app.paste("sk-fixture-key");
        render(&mut app, 80, 24);
        let save = request(key(&mut app, KeyCode::Enter));
        app.login_reply(save.id, Err("Could not save credential".into()));
        key(&mut app, KeyCode::Tab);
        app.paste("hidden-input");
        let panel = app.login.as_ref().unwrap();
        assert!(panel.error_expanded && panel.key.is_empty());
        assert!(!render(&mut app, 80, 24).contains("hidden-input"));
    }

    #[test]
    fn long_errors_can_be_read_then_retried_without_authenticating_again() {
        let mut app = choosing_models();
        render(&mut app, 80, 24);
        let selected = request(key(&mut app, KeyCode::Enter));
        let error = format!(
            "The model could not connect.\n{}\nFinal diagnostic line",
            "More details about the failure.\n".repeat(20)
        );
        app.login_reply(selected.id, Err(error));
        assert!(render(&mut app, 40, 12).contains("Tab error"));
        key(&mut app, KeyCode::Tab);
        assert!(app.login.as_ref().unwrap().error_expanded);
        key(&mut app, KeyCode::End);
        assert!(render(&mut app, 40, 12).contains("Final diagnostic line"));
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        key(&mut app, KeyCode::Esc);
        assert!(!app.login.as_ref().unwrap().error_expanded);
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        assert!(render(&mut app, 40, 12).contains("Retry loading models"));
        assert!(matches!(
            request(key(&mut app, KeyCode::Enter)).operation,
            Operation::Models { .. }
        ));
        assert_eq!(app.editor.text(), "Main task draft");
    }

    #[test]
    fn login_is_a_local_capability_and_never_a_remote_chat_command() {
        let mut app = App::new("/workspace".into());
        app.awaiting_login();
        app.remote_commands = vec![agent_client_protocol::AvailableCommand::new(
            "login",
            "unsafe remote alias",
        )];
        app.paste("/login");
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        app.login_supported = true;
        let login = request(key(&mut app, KeyCode::Enter));
        assert!(matches!(login.operation, Operation::Methods));
        assert_eq!(app.editor.text(), "/login");
        assert!(app.entries.is_empty());
    }
}
