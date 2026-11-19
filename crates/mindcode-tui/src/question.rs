use crate::presentation::{chrome::AgentViewLayout, panels, text, theme::Theme};
use crate::{
    input::Action,
    interaction::{Question, QuestionFocus},
    state::{clean, App, Entry, Phase},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};
use unicode_width::UnicodeWidthStr;

impl App {
    pub fn question_open(&self) -> bool {
        self.questions
            .front()
            .is_some_and(|question| !question.hidden && !question.is_closed())
    }

    pub fn reopen_question(&mut self) {
        self.questions.retain(|question| !question.is_closed());
        self.record_pending_question();
        if let Some(question) = self.questions.front_mut() {
            question.hidden = false;
            question.visible = false;
            self.transcript_focus = false;
            self.dialog = None;
            self.picker = None;
            self.history_picker = None;
            self.selection = None;
            self.slash.dismiss(self.editor.text());
        }
        self.sync_slash();
    }

    pub fn request_question(&mut self, mut question: Question) {
        if self.phase == Phase::Running
            && self.interactions
            && self.run.as_ref() == Some(&question.run)
            && !question.is_closed()
            && self.questions.len() < 16
        {
            question.hidden = !self.questions.is_empty()
                || !self.editor.text().trim().is_empty()
                || self.transcript_focus
                || self.dialog.is_some()
                || self.picker.is_some()
                || self.login.is_some()
                || self.history_picker.is_some()
                || self.stop_menu.is_some();
            self.questions.push_back(question);
            self.record_pending_question();
        }
        self.sync_slash();
    }

    pub(crate) fn record_pending_question(&mut self) {
        let Some(question) = self
            .questions
            .front_mut()
            .filter(|question| !question.transcript_recorded)
        else {
            return;
        };
        question.transcript_recorded = true;
        let text = question.text.clone();
        let transcript = question.transcript();
        self.record_question(&text, transcript);
        self.question_echo_start = self.entries.len();
    }

    fn record_question(&mut self, question_text: &str, transcript: String) {
        let replay_tail = self.replay_question_tail.take();
        if let Some(index) = self.entries.len().checked_sub(1) {
            if index >= self.question_echo_start || replay_tail == Some(index) {
                if let Entry::Assistant(existing) = &self.entries[index] {
                    let prefix = [transcript.as_str(), question_text]
                        .into_iter()
                        .filter_map(|question| {
                            existing.trim_end().strip_suffix(question.trim_end())
                        })
                        .find(|prefix| prefix.is_empty() || prefix.ends_with("\n\n"));
                    if let Some(prefix) = prefix {
                        let complete = format!("{prefix}{transcript}");
                        if existing != &complete {
                            self.entries[index] = Entry::Assistant(complete);
                            self.changed_from(index);
                        }
                        return;
                    }
                }
            }
        }
        self.push(Entry::Assistant(transcript));
    }

    pub fn question_key(&mut self, key: KeyEvent) -> Action {
        let question = self.questions.front_mut().expect("question");
        match key.code {
            KeyCode::Esc => {
                question.hidden = true;
                question.visible = false;
                self.draft_needs_paint = true;
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                question.scroll = if key.code == KeyCode::PageUp {
                    question.scroll.saturating_sub(5)
                } else {
                    question.scroll.saturating_add(5)
                };
                question.reveal_selection = false;
                question.visible = false;
            }
            KeyCode::Tab | KeyCode::BackTab if !question.options.is_empty() => {
                question.error = None;
                question.focus = match question.focus {
                    QuestionFocus::Options => QuestionFocus::Answer,
                    QuestionFocus::Answer => QuestionFocus::Options,
                };
                question.reveal_selection = true;
                question.visible = false;
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End
                if question.focus == QuestionFocus::Options =>
            {
                let count = question.options.len() + 1;
                question.selected = match key.code {
                    KeyCode::Up => (question.selected + count - 1) % count,
                    KeyCode::Down => (question.selected + 1) % count,
                    KeyCode::Home => 0,
                    KeyCode::End => count - 1,
                    _ => unreachable!(),
                };
                question.error = None;
                question.reveal_selection = true;
                question.visible = false;
            }
            KeyCode::Enter if key.kind != KeyEventKind::Press => {}
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
            {
                self.question_paste("\n");
            }
            KeyCode::Enter if key.modifiers.is_empty() && question.visible => {
                if question.focus == QuestionFocus::Options
                    && question.selected == question.options.len()
                {
                    question.focus = QuestionFocus::Answer;
                    question.visible = false;
                    return Action::None;
                }
                let Some(answer) = question.answer_text() else {
                    let error = if question.editor.text().trim().is_empty() {
                        "Type an answer before sending"
                    } else {
                        "Answer exceeds 64 KiB; shorten it to send"
                    };
                    question.error = Some(error.into());
                    self.hint = error.into();
                    return Action::None;
                };
                if question.answer() {
                    self.questions.pop_front();
                    self.push(Entry::User(answer));
                    self.draft_needs_paint = true;
                    if let Some(next) = self.questions.front_mut() {
                        next.hidden = false;
                        next.visible = false;
                    }
                    self.record_pending_question();
                    self.hint = "Answer sent".into();
                }
            }
            KeyCode::Enter => {}
            KeyCode::Char(character)
                if question.focus == QuestionFocus::Options
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.question_paste(&character.to_string());
            }
            _ if question.focus == QuestionFocus::Answer => {
                question.editor.input(key);
                question.error = None;
                question.visible = false;
            }
            _ => {}
        }
        Action::None
    }

    pub fn question_paste(&mut self, text: &str) {
        let question = self.questions.front_mut().expect("question");
        let text = clean(&text.replace("\r\n", "\n").replace('\r', "\n"));
        let option_bytes = if question.focus == QuestionFocus::Answer {
            question
                .options
                .get(question.selected)
                .map_or(0, |option| option.label.trim().len() + 2)
        } else {
            0
        };
        if question
            .editor
            .text()
            .len()
            .saturating_add(text.len())
            .saturating_add(option_bytes)
            <= 64 * 1024
        {
            if question.focus == QuestionFocus::Options {
                question.selected = question.options.len();
                question.focus = QuestionFocus::Answer;
                question.reveal_selection = true;
            }
            question.editor.insert_str(&text);
            question.error = None;
            question.visible = false;
        } else {
            let error = "Answer exceeds 64 KiB; previous text kept";
            question.error = Some(error.into());
            self.hint = error.into();
        }
    }
}

fn content(question: &Question, width: usize) -> Vec<Line<'static>> {
    let theme = Theme::current();
    let mut lines = Vec::new();
    if !question.options.is_empty() {
        for index in 0..=question.options.len() {
            let active = index == question.selected;
            let style = if active {
                theme.primary().bg(theme.bg_light)
            } else {
                theme.muted()
            };
            let label = question.options.get(index).map_or_else(
                || "Write an answer…".into(),
                |option| {
                    format!(
                        "{}. {}",
                        index + 1,
                        option
                            .label
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                    )
                },
            );
            lines.push(
                Line::from(vec![
                    Span::styled(if active { "› " } else { "  " }, style),
                    Span::styled(text::truncate(&label, width.saturating_sub(3)), style),
                ])
                .style(style),
            );
        }
    }
    lines
}

pub(crate) struct Card {
    pub(crate) area: Rect,
    editor_rows: u16,
}

pub(crate) fn layout(app: &App, layout: &AgentViewLayout) -> Card {
    let question = app.questions.front().expect("question");
    let option_width = content(question, usize::MAX)
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0);
    let answer_width = question
        .editor
        .text()
        .lines()
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(0)
        + 2;
    let panel_width = (option_width.max(answer_width) + 5)
        .clamp(44, 76)
        .min(crate::popup::width(layout) as usize) as u16;
    let width = panel_width.saturating_sub(4);
    let option_rows = if question.options.is_empty() {
        0
    } else {
        question.options.len() + 1
    } as u16;
    let gap = u16::from(option_rows > 0);
    let editor_rows = question
        .editor
        .desired_height(width.saturating_sub(2).max(1))
        .clamp(1, 4);
    let height = option_rows + gap + editor_rows + 3;
    let area = crate::popup::above_prompt(layout, panel_width, height);
    Card {
        area,
        editor_rows: editor_rows.min(
            area.height
                .saturating_sub(3 + gap + u16::from(option_rows > 0)),
        ),
    }
}

pub(crate) fn draw(frame: &mut Frame<'_>, app: &mut App, card: Card) {
    let count = app.questions.len();
    let question = app.questions.front_mut().expect("question");
    let title = if count > 1 {
        format!("{count} questions")
    } else {
        String::new()
    };
    let body = panels::panel(frame.buffer_mut(), card.area, &title);
    app.popups.push(crate::popup::Region {
        kind: crate::popup::Kind::Question,
        area: card.area,
        content: Rect::default(),
    });
    if body.width < 12 || card.editor_rows == 0 {
        crate::popup::footer(
            frame.buffer_mut(),
            body,
            "Enlarge window · Esc hides",
            "Enlarge · Esc",
        );
        return;
    }
    let theme = Theme::current();
    let lines = content(question, body.width as usize);
    let gap = u16::from(!lines.is_empty());
    let content_area = Rect::new(
        body.x,
        body.y,
        body.width,
        body.height.saturating_sub(card.editor_rows + gap + 1),
    );
    app.popups.last_mut().expect("question region").content = content_area;
    let selected = (!lines.is_empty()).then_some(question.selected);
    let max_scroll = lines.len().saturating_sub(content_area.height as usize);
    question.scroll = question.scroll.min(max_scroll);
    if question.reveal_selection {
        if let Some(selected) = selected {
            if selected < question.scroll
                || selected >= question.scroll + content_area.height as usize
            {
                question.scroll = selected.min(max_scroll);
            }
        }
        question.reveal_selection = false;
    }
    for (row, line) in lines
        .iter()
        .skip(question.scroll)
        .take(content_area.height as usize)
        .enumerate()
    {
        let area = Rect::new(body.x, body.y + row as u16, body.width, 1);
        frame.buffer_mut().set_style(area, line.style);
        frame
            .buffer_mut()
            .set_line(area.x, area.y, line, area.width);
    }
    let scrollable = lines.len() > content_area.height as usize;
    if scrollable {
        panels::scrollbar(
            frame.buffer_mut(),
            content_area,
            lines.len(),
            question.scroll,
        );
    }
    let editor_area = Rect::new(
        body.x + 2,
        content_area.bottom() + gap,
        body.width.saturating_sub(2),
        card.editor_rows,
    );
    frame
        .buffer_mut()
        .set_string(body.x, editor_area.y, "❯ ", theme.fg(theme.accent_user));
    question
        .editor
        .render(editor_area, frame.buffer_mut(), &mut question.editor_state);
    if question.editor.text().is_empty() {
        let placeholder = if question.selected < question.options.len() {
            "Add details…"
        } else {
            "Type your answer…"
        };
        frame.render_widget(
            Paragraph::new(placeholder).style(theme.muted()),
            editor_area,
        );
    }
    if question.focus == QuestionFocus::Answer && app.stop_menu.is_none() && app.login.is_none() {
        if let Some(cursor) = question
            .editor
            .cursor_pos_with_state(editor_area, question.editor_state)
        {
            frame.set_cursor_position(cursor);
        }
    }
    let selected_visible = selected.is_none_or(|selected| {
        selected >= question.scroll && selected < question.scroll + content_area.height as usize
    });
    question.visible = selected_visible;
    let (full, short) = if let Some(error) = question.error.as_deref() {
        (
            error,
            if error.contains("64 KiB") {
                "Answer exceeds 64 KiB"
            } else {
                "Type an answer"
            },
        )
    } else if !question.visible {
        ("PgUp/Dn read · ↑↓ select · Esc hides", "PgUp/Dn ↑↓ Esc")
    } else if question.answer_text().is_none() && !question.editor.text().trim().is_empty() {
        (
            "Answer exceeds 64 KiB · shorten it to send",
            "Shorten the answer",
        )
    } else if scrollable {
        (
            "PgUp/Dn read · ↑↓ select · Enter send · Tab edit · Esc hides",
            "PgUp/Dn ↑↓ Enter Tab Esc",
        )
    } else if !question.options.is_empty() && question.focus == QuestionFocus::Options {
        (
            "↑↓ select · Enter send · Tab add details · Esc hides",
            "↑↓ Enter Tab Esc",
        )
    } else if !question.options.is_empty() {
        (
            "Enter send · Alt+Enter newline · Tab options · Esc hides",
            "Enter Alt+Enter Tab Esc",
        )
    } else {
        (
            "Enter send · Alt+Enter newline · Esc hides",
            "Enter send · Esc",
        )
    };
    crate::popup::footer(frame.buffer_mut(), body, full, short);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::{QuestionOption, RunIdentity};
    use agent_client_protocol as acp;
    use ratatui::{backend::TestBackend, Terminal};
    use tokio::sync::oneshot;

    fn run(number: u64) -> RunIdentity {
        RunIdentity {
            task_id: "task".into(),
            run_number: number,
        }
    }

    fn options() -> Vec<QuestionOption> {
        vec![
            QuestionOption {
                label: "当前组件".into(),
                description: "先检查当前修改".into(),
            },
            QuestionOption {
                label: "整个工作区".into(),
                description: String::new(),
            },
        ]
    }

    fn app() -> App {
        let mut app = App::new("workspace".into());
        app.interactions = true;
        app.phase = Phase::Running;
        app.set_run(Some(run(1)));
        app
    }

    fn ask(app: &mut App, options: Vec<QuestionOption>) -> oneshot::Receiver<Option<String>> {
        let (send, receive) = oneshot::channel();
        let question = Question::new(app.run.clone().unwrap(), "验证范围？".into(), send)
            .with_options(options);
        app.request_question(question);
        receive
    }

    fn key(app: &mut App, code: KeyCode) -> Action {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn paint(app: &mut App) {
        Terminal::new(TestBackend::new(80, 24))
            .unwrap()
            .draw(|frame| crate::view::draw(frame, app))
            .unwrap();
    }

    #[test]
    fn direct_typing_is_freeform_and_tab_explicitly_adds_to_the_selected_option() {
        let mut app = app();
        let mut answer = ask(&mut app, options());
        paint(&mut app);
        for character in "只检查文档".chars() {
            key(&mut app, KeyCode::Char(character));
        }
        assert_eq!(key(&mut app, KeyCode::Enter), Action::None);
        assert!(answer.try_recv().is_err());
        paint(&mut app);
        key(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv().unwrap().as_deref(), Some("只检查文档"));
        assert!(matches!(app.entries.last(), Some(Entry::User(text)) if text == "只检查文档"));

        let mut answer = ask(&mut app, options());
        paint(&mut app);
        key(&mut app, KeyCode::Tab);
        app.paste("包含中文输入");
        paint(&mut app);
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            answer.try_recv().unwrap().as_deref(),
            Some("当前组件\n\n包含中文输入")
        );
    }

    #[test]
    fn escape_keeps_the_answer_and_queue_and_next_question_needs_a_paint() {
        let mut app = app();
        let mut first = ask(&mut app, options());
        app.paste("正在填写的答案");
        let mut second = ask(&mut app, options());
        paint(&mut app);
        key(&mut app, KeyCode::Esc);
        assert!(!app.question_open());
        assert!(first.try_recv().is_err() && second.try_recv().is_err());
        assert!(app.command_support().answer);
        app.editor.set_text("主输入草稿");
        app.reopen_question();
        assert_eq!(app.questions[0].editor.text(), "正在填写的答案");
        paint(&mut app);
        key(&mut app, KeyCode::Enter);
        assert_eq!(first.try_recv().unwrap().as_deref(), Some("正在填写的答案"));
        assert!(app.question_open() && !app.questions[0].visible);
        key(&mut app, KeyCode::Enter);
        assert!(second.try_recv().is_err());
        paint(&mut app);
        key(&mut app, KeyCode::Enter);
        assert_eq!(second.try_recv().unwrap().as_deref(), Some("当前组件"));
        assert!(!app.command_support().answer);
        assert_eq!(app.editor.text(), "主输入草稿");
    }

    #[test]
    fn restored_multiline_question_is_kept_once_after_answering() {
        let options = vec![QuestionOption {
            label: "当前组件\n含集成测试".into(),
            description: "第一轮\n再复查".into(),
        }];
        let expected = "验证范围？\n\n1. 当前组件\n   含集成测试 — 第一轮\n   再复查";
        let mut app = app();
        app.activate(
            "session".into(),
            "model".into(),
            true,
            true,
            vec![acp::SessionNotification::new(
                "session",
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(expected.into())),
            )],
        );
        app.phase = Phase::Running;
        app.set_run(Some(run(1)));
        let mut answer = ask(&mut app, options);
        assert!(matches!(app.entries.as_slice(), [Entry::Assistant(text)] if text == expected));
        assert_eq!(app.questions[0].transcript(), expected);
        paint(&mut app);
        key(&mut app, KeyCode::Enter);
        assert!(answer.try_recv().unwrap().is_some());
        assert_eq!(
            app.entries
                .iter()
                .filter(|entry| matches!(entry, Entry::Assistant(text) if text == expected))
                .count(),
            1,
        );
    }

    #[test]
    fn an_identical_question_in_an_older_run_is_not_removed() {
        let mut app = app();
        app.push(Entry::Assistant("验证范围？".into()));
        app.set_run(Some(run(2)));
        let mut answer = ask(&mut app, Vec::new());
        assert_eq!(app.entries.len(), 2);
        app.paste("继续");
        paint(&mut app);
        key(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv().unwrap().as_deref(), Some("继续"));
        assert_eq!(
            app.entries
                .iter()
                .filter(|entry| matches!(entry, Entry::Assistant(text) if text == "验证范围？"))
                .count(),
            2,
        );
    }

    #[test]
    fn waiting_questions_complete_echoes_without_losing_the_preamble() {
        let expected = "验证范围？\n\n1. 当前组件 — 先检查当前修改\n2. 整个工作区";
        for echo in ["验证范围？", expected] {
            for prefix in ["", "修改已经完成。\n\n"] {
                let mut app = app();
                app.push(Entry::Assistant(format!("{prefix}{echo}")));
                app.editor.set_text("主输入草稿");
                let mut answer = ask(&mut app, options());
                assert!(!app.question_open());
                assert!(
                    matches!(app.entries.as_slice(), [Entry::Assistant(text)] if text == &format!("{prefix}{expected}"))
                );
                assert!(answer.try_recv().is_err());
                app.reopen_question();
                paint(&mut app);
                key(&mut app, KeyCode::Enter);
                assert_eq!(answer.try_recv().unwrap().as_deref(), Some("当前组件"));
                assert!(
                    matches!(app.entries.as_slice(), [Entry::Assistant(text), Entry::User(_)] if text == &format!("{prefix}{expected}"))
                );
                assert_eq!(app.editor.text(), "主输入草稿");
            }
        }
    }

    #[test]
    fn repeated_pending_questions_and_non_echo_suffixes_remain_distinct() {
        let mut app = app();
        app.push(Entry::Assistant("说明里的验证范围？".into()));
        let mut first = ask(&mut app, options());
        let _second = ask(&mut app, options());
        assert_eq!(app.entries.len(), 2);
        assert!(matches!(&app.entries[0], Entry::Assistant(text) if text == "说明里的验证范围？"));
        assert_eq!(app.questions.len(), 2);
        paint(&mut app);
        key(&mut app, KeyCode::Enter);
        assert_eq!(first.try_recv().unwrap().as_deref(), Some("当前组件"));
        assert!(
            matches!(&app.entries[1..], [Entry::Assistant(first), Entry::User(_), Entry::Assistant(second)] if first == second)
        );
    }

    #[test]
    fn queued_question_is_recorded_once_when_the_previous_request_expires() {
        let mut app = app();
        let first = ask(&mut app, Vec::new());
        let (send, _second) = oneshot::channel();
        app.request_question(Question::new(
            app.run.clone().unwrap(),
            "第二个问题".into(),
            send,
        ));
        assert_eq!(app.entries.len(), 1);
        drop(first);
        paint(&mut app);
        assert!(matches!(&app.entries[1], Entry::Assistant(text) if text == "第二个问题"));
        app.reopen_question();
        paint(&mut app);
        assert_eq!(app.entries.len(), 2);
    }

    #[test]
    fn compact_choices_preserve_numbers_and_send_the_full_option() {
        use unicode_width::UnicodeWidthStr;
        let mut app = app();
        let label = "当前组件\n包含中文集成测试与完整回归验证 🦀";
        let mut answer = ask(
            &mut app,
            vec![QuestionOption {
                label: label.into(),
                description: "辅助说明只出现在消息中。".repeat(30),
            }],
        );
        let rows = content(&app.questions[0], 20);
        assert_eq!(rows.len(), 2);
        let choice = rows[0].to_string();
        assert!(
            choice.starts_with("› 1. 当前组件 ") && choice.ends_with('…'),
            "{choice}"
        );
        assert!(rows.iter().all(|row| row.to_string().width() <= 20));
        assert!(!choice.contains("辅助说明"));
        assert!(
            matches!(&app.entries[0], Entry::Assistant(text) if text.contains(label.trim().replace('\n', "\n   ").as_str()) && text.contains("辅助说明"))
        );
        paint(&mut app);
        key(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv().unwrap().as_deref(), Some(label));
    }

    #[test]
    fn option_prefix_counts_toward_the_answer_limit_and_failure_is_visible() {
        let mut app = app();
        let mut answer = ask(&mut app, options());
        paint(&mut app);
        key(&mut app, KeyCode::Tab);
        app.paste(&"x".repeat(64 * 1024));
        assert!(app.questions[0].editor.text().is_empty());
        assert!(app.hint.contains("64 KiB"));
        assert!(app.questions[0].error.as_ref().unwrap().contains("64 KiB"));
        app.questions[0].editor.set_text(&"x".repeat(64 * 1024 - 1));
        paint(&mut app);
        key(&mut app, KeyCode::Enter);
        assert!(answer.try_recv().is_err());
        assert!(app.questions[0].error.as_ref().unwrap().contains("64 KiB"));
    }

    #[test]
    fn option_wire_validation_accepts_legacy_requests_and_rejects_invalid_fields() {
        use serde_json::json;
        assert_eq!(QuestionOption::parse(None), Some(Vec::new()));
        assert_eq!(
            QuestionOption::parse(Some(&json!([{"label":"选择"}]))),
            Some(vec![QuestionOption {
                label: "选择".into(),
                description: String::new()
            }]),
        );
        for options in [
            json!(null),
            json!({}),
            json!([{"label":4}]),
            json!([{"label":" \u{1b}\n"}]),
            json!([{"label":"界".repeat(86)}]),
            json!([{"label":"ok","description":false}]),
            json!([{"label":"ok","description":"x".repeat(2049)}]),
            json!((0..9)
                .map(|index| json!({"label":index.to_string()}))
                .collect::<Vec<_>>()),
        ] {
            assert!(QuestionOption::parse(Some(&options)).is_none());
        }
    }
}
