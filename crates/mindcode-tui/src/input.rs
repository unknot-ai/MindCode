use crate::{
    slash::{self, Command},
    state::{App, Dialog, Entry, Phase, StopMenu},
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;

#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    None,
    Prompt(String),
    Cancel,
    Quit,
    NewSession,
    LoadSession(String),
    ListSessions(u64),
    SetConfig {
        id: String,
        value: String,
        draft: String,
    },
    Enqueue {
        id: String,
        text: String,
    },
    SendNow(String),
    ResumeQueue,
    Compact,
    Heartbeat(Option<bool>),
    Login(crate::login::Request),
}

impl App {
    pub fn mouse(&mut self, mouse: MouseEvent) {
        // State changes and resizes must be painted before coordinates are used.
        if self.transcript_area.is_empty()
            || self.active_popup() != self.popups.last().map(|popup| popup.kind)
        {
            self.selection = self
                .selection
                .take()
                .filter(|selection| !selection.dragging);
            return;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && self
                .question_pending_area
                .contains(Position::new(mouse.column, mouse.row))
        {
            self.reopen_question();
            return;
        }
        let down = match mouse.kind {
            MouseEventKind::ScrollUp => false,
            MouseEventKind::ScrollDown => true,
            MouseEventKind::Down(MouseButton::Left)
            | MouseEventKind::Drag(MouseButton::Left)
            | MouseEventKind::Up(MouseButton::Left) => return self.select_with(mouse),
            _ => return,
        };
        let position = Position::new(mouse.column, mouse.row);
        if let Some(index) = self
            .popups
            .iter()
            .rposition(|popup| popup.area.contains(position))
        {
            if index + 1 == self.popups.len() {
                self.popup_wheel(self.popups[index], position, down);
            }
            return;
        }
        if !self.transcript_area.contains(position) {
            return;
        }
        let max = self
            .rendered
            .len()
            .saturating_add(self.transcript_padding)
            .saturating_sub(self.viewport_height);
        if max == 0 {
            return;
        }
        self.scroll = if down {
            self.scroll.saturating_add(3).min(max)
        } else {
            self.scroll.saturating_sub(3)
        };
        self.reveal_selection = false;
        self.follow = down && self.scroll == max;
        if self.follow {
            self.unread = false;
        }
    }

    fn popup_wheel(&mut self, popup: crate::popup::Region, position: Position, down: bool) {
        use crate::popup::Kind;
        let arrow = if down { KeyCode::Down } else { KeyCode::Up };
        let page = if down {
            KeyCode::PageDown
        } else {
            KeyCode::PageUp
        };
        let content = popup.content.contains(position);
        let code = match popup.kind {
            Kind::Approval if content => page,
            Kind::Approval if self.approval_visible => arrow,
            Kind::Question if content => page,
            Kind::Dialog if content => page,
            Kind::History if content => {
                self.history_picker
                    .as_mut()
                    .expect("history picker")
                    .move_selection(down, 1);
                return;
            }
            Kind::Settings | Kind::Login | Kind::Stop | Kind::Slash if content => arrow,
            _ => return,
        };
        // Navigation keys cannot submit an answer, approval or login action.
        self.key(KeyEvent::new(code, KeyModifiers::NONE));
        if let Some(menu) = self.stop_menu.as_mut() {
            menu.visible = false;
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        if self.login.is_some() {
            return self.login_key(key);
        }
        if self.permissions.front().is_some_and(|p| p.is_closed()) {
            self.approval_visible = false;
        }
        self.permissions.retain(|p| !p.is_closed());
        self.questions.retain(|q| !q.is_closed());
        if self.phase != Phase::Running {
            self.stop_menu = None;
        }
        if key.code != KeyCode::Enter || !key.modifiers.is_empty() {
            self.promote = None;
        }
        self.sync_slash();
        let action = self.key_inner(key);
        self.sync_slash();
        action
    }

    fn key_inner(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('d') {
            self.permissions.clear();
            self.questions.clear();
            return Action::Quit;
        }
        let ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
        if let Some(menu) = self.stop_menu.as_mut() {
            match key.code {
                KeyCode::Esc => self.stop_menu = None,
                KeyCode::Up | KeyCode::Down => menu.selected = 1 - menu.selected,
                KeyCode::Char(c @ '1'..='2') if key.modifiers.is_empty() => {
                    menu.selected = (c as u8 - b'1') as usize;
                }
                KeyCode::Enter
                    if key.modifiers.is_empty()
                        && key.kind == KeyEventKind::Press
                        && menu.visible =>
                {
                    let cancel = menu.selected == 0;
                    self.stop_menu = None;
                    if cancel {
                        self.dialog = None;
                        self.picker = None;
                        self.slash.dismiss(self.editor.text());
                        return self.cancel_turn();
                    }
                    self.permissions.clear();
                    self.questions.clear();
                    return Action::Quit;
                }
                _ => {}
            }
            return Action::None;
        }
        if (ctrl_c || key.code == KeyCode::Esc) && self.selection_span().is_some() {
            if ctrl_c {
                // Release already copied it; the habitual Ctrl+C copies it again.
                self.copy_request = self.selection_text();
            }
            self.selection = None;
            return Action::None;
        }
        if ctrl_c && self.phase == Phase::Running {
            self.stop_menu = Some(StopMenu {
                selected: 0,
                visible: false,
            });
            return Action::None;
        }
        if ctrl_c && self.busy() {
            self.dialog = None;
            self.picker = None;
            self.slash.dismiss(self.editor.text());
            return self.cancel_turn();
        }
        if !self.permissions.is_empty() {
            if ctrl_c {
                self.permissions.clear();
                return self.cancel_turn();
            }
            if key.code == KeyCode::Esc {
                self.permissions.pop_front();
                self.approval_visible = false;
                return Action::None;
            }
            // The Enter that follows queuing was promised to the message; an
            // approval that appeared in between is not what it answers.
            if self.promote.is_some() && key.kind == KeyEventKind::Press {
                let action = self.send_now();
                self.promote = None;
                return action;
            }
            if !self.approval_visible {
                return Action::None;
            }
            let permission = self.permissions.front_mut().expect("nonempty queue");
            let count = permission.options.len();
            let previous = permission.selected;
            let chosen = match key.code {
                KeyCode::Up if count > 0 => {
                    permission.selected = (permission.selected + count - 1) % count;
                    None
                }
                KeyCode::Down if count > 0 => {
                    permission.selected = (permission.selected + 1) % count;
                    None
                }
                KeyCode::Home => {
                    permission.selected = 0;
                    None
                }
                KeyCode::End => {
                    permission.selected = count.saturating_sub(1);
                    None
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    permission.expanded = !permission.expanded;
                    permission.scroll = 0;
                    None
                }
                KeyCode::PageUp => {
                    permission.scroll = permission
                        .scroll
                        .saturating_sub(permission.detail_height.clamp(1, 5));
                    None
                }
                KeyCode::PageDown => {
                    permission.expanded = true;
                    permission.scroll = permission
                        .scroll
                        .saturating_add(permission.detail_height.clamp(1, 5))
                        .min(permission.rendered.len().saturating_sub(1));
                    None
                }
                KeyCode::Enter if key.modifiers.is_empty() && key.kind == KeyEventKind::Press => {
                    Some(permission.selected)
                }
                KeyCode::Char(c @ '1'..='9') if key.modifiers.is_empty() => {
                    let index = (c as u8 - b'1') as usize;
                    if index < count {
                        permission.selected = index;
                    }
                    None
                }
                _ => None,
            };
            if permission.selected != previous {
                self.approval_visible = false;
                permission.scroll = 0;
            }
            if let Some(index) = chosen {
                if let Some(label) = permission.choose(index) {
                    self.draft_needs_paint = true;
                    let demo = permission.demo;
                    self.permissions.pop_front();
                    self.approval_visible = false;
                    if demo {
                        self.push(Entry::Notice(format!(
                            "Approval demo: {label}; no tool was run"
                        )));
                    } else {
                        self.hint = format!("Selected: {label}");
                    }
                }
            }
            return Action::None;
        }
        if self.question_open() {
            return self.question_key(key);
        }
        if self.history_picker.is_some() {
            if key.code == KeyCode::Esc || ctrl_c {
                self.history_picker = None;
                self.slash.dismiss(self.editor.text());
                return Action::None;
            }
            if key.code == KeyCode::Enter
                && key.kind == KeyEventKind::Press
                && key.modifiers.is_empty()
            {
                return self.confirm_history();
            }
            let picker = self.history_picker.as_mut().expect("history picker");
            match key.code {
                KeyCode::Up => picker.move_selection(false, 1),
                KeyCode::Down => picker.move_selection(true, 1),
                KeyCode::PageUp => picker.move_selection(false, 5),
                KeyCode::PageDown => picker.move_selection(true, 5),
                KeyCode::Home => picker.select(0),
                KeyCode::End => picker.select(picker.sessions.len().saturating_sub(1)),
                _ => {}
            }
            return Action::None;
        }
        if self.picker.is_some() {
            return self.settings_key(key);
        }
        if let Some(dialog) = &mut self.dialog {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => self.dialog = None,
                _ if ctrl_c => self.dialog = None,
                KeyCode::Up => dialog.scroll = dialog.scroll.saturating_sub(1),
                KeyCode::Down => dialog.scroll = dialog.scroll.saturating_add(1),
                KeyCode::PageUp => dialog.scroll = dialog.scroll.saturating_sub(5),
                KeyCode::PageDown => dialog.scroll = dialog.scroll.saturating_add(5),
                KeyCode::Home => dialog.scroll = 0,
                KeyCode::End => dialog.scroll = usize::MAX,
                _ => {}
            }
            return Action::None;
        }
        if self.slash.open {
            match key.code {
                KeyCode::Esc => {
                    self.slash.dismiss(self.editor.text());
                    return Action::None;
                }
                _ if ctrl_c => {
                    self.slash.dismiss(self.editor.text());
                    return Action::None;
                }
                KeyCode::Up | KeyCode::BackTab => {
                    self.slash.move_selection(false);
                    return Action::None;
                }
                KeyCode::Down => {
                    self.slash.move_selection(true);
                    return Action::None;
                }
                KeyCode::Tab => {
                    if let Some(item) = self.slash.matches.get(self.slash.selected) {
                        self.editor.set_text(&format!("/{} ", item.name));
                        self.editor.set_cursor(self.editor.text().len());
                        self.hint = item
                            .input_hint
                            .clone()
                            .unwrap_or_else(|| "Enter to run the command".into());
                    }
                    return Action::None;
                }
                KeyCode::Enter
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
                {
                    if let Some(item) = self.slash.matches.get(self.slash.selected).cloned() {
                        if matches!(
                            item.command,
                            Command::Model
                                | Command::Permissions
                                | Command::Resume
                                | Command::Compact
                                | Command::Heartbeat
                                | Command::Login
                                | Command::Answer
                        ) && (key.kind != KeyEventKind::Press || !key.modifiers.is_empty())
                        {
                            return Action::None;
                        }
                        return self.execute_command(item, "");
                    }
                    self.hint = "Unknown command; type / to list commands".into();
                    return Action::None;
                }
                _ => {}
            }
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.busy() {
                return self.cancel_turn();
            }
            self.hint = "Ctrl+D to quit; input kept".into();
            return Action::None;
        }
        match key.code {
            KeyCode::Esc if self.transcript_focus => self.transcript_focus = false,
            KeyCode::Tab | KeyCode::BackTab => {
                self.transcript_focus = !self.transcript_focus;
                if self.transcript_focus {
                    self.selected = self.entries.len().saturating_sub(1);
                    self.reveal_selection = true;
                }
            }
            KeyCode::PageUp => self.page(false),
            KeyCode::PageDown => self.page(true),
            KeyCode::End
                if self.transcript_focus || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.follow = true;
                self.unread = false;
            }
            KeyCode::Home if self.transcript_focus => {
                self.scroll = 0;
                self.follow = false;
            }
            KeyCode::Up if self.transcript_focus => self.select(false),
            KeyCode::Down if self.transcript_focus => self.select(true),
            KeyCode::Left if self.transcript_focus => self.expand(Some(false)),
            KeyCode::Right if self.transcript_focus => self.expand(Some(true)),
            KeyCode::Enter if self.transcript_focus => self.expand(None),
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
            {
                self.editor.insert_str("\n");
            }
            KeyCode::Enter => {
                if self.draft_needs_paint {
                    self.hint = "The input box is not visible yet; draft not sent".into();
                    return Action::None;
                }
                let text = self.editor.text().to_owned();
                if [
                    "/model",
                    "/permissions",
                    "/resume",
                    "/compact",
                    "/login",
                    "/answer",
                ]
                .iter()
                .any(|prefix| text.starts_with(prefix))
                    && (key.kind != KeyEventKind::Press || !key.modifiers.is_empty())
                {
                    return Action::None;
                }
                if text.starts_with('/') {
                    if let Some((item, args)) = slash::Slash::invocation(
                        &text,
                        self.demo,
                        &self.remote_commands,
                        self.command_support(),
                    ) {
                        return self.execute_command(item, &args);
                    }
                    self.hint = "Unknown command; type / to list commands".into();
                    return Action::None;
                }
                if self.compacting() {
                    self.hint = "Context compaction is in progress; draft kept".into();
                    return Action::None;
                }
                if matches!(self.phase, Phase::Ready | Phase::Running) && !text.trim().is_empty() {
                    if text.len() > 64 * 1024 {
                        self.hint = "Message exceeds 64 KiB; shorten it to send".into();
                    } else if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
                        return Action::None;
                    } else if self.phase == Phase::Running || self.has_pending_inputs() {
                        return self.enqueue(text);
                    } else {
                        self.clear_editor();
                        return Action::Prompt(text);
                    }
                } else if text.is_empty()
                    && key.kind == KeyEventKind::Press
                    && key.modifiers.is_empty()
                {
                    if self.phase == Phase::Running {
                        return self.send_now();
                    }
                    if self.phase == Phase::Ready {
                        return self.resume_queue();
                    }
                } else if self.phase != Phase::Ready {
                    self.hint = match self.phase {
                        Phase::Connecting => "Not connected yet; draft not sent",
                        Phase::Setup => "Use /login first; draft not sent",
                        Phase::Running => {
                            "The turn is still running; draft not sent. Press Enter when it ends"
                        }
                        Phase::Cancelling => "Cancelling; draft not sent",
                        Phase::Disconnected => "Agent disconnected; draft not sent",
                        Phase::Ready => unreachable!(),
                    }
                    .into();
                }
            }
            _ if !self.transcript_focus => {
                self.editor.input(key);
            }
            _ => {}
        }
        Action::None
    }

    pub fn clear_editor(&mut self) {
        self.editor.set_text("");
        self.editor.clear_history();
        self.editor_state = crate::presentation::TextAreaState::default();
        self.slash = slash::Slash::default();
    }

    pub fn paste(&mut self, text: &str) {
        if self.login.is_some() {
            self.login_paste(text);
            return;
        }
        self.promote = None;
        self.questions.retain(|q| !q.is_closed());
        if self.permissions.is_empty() && self.question_open() {
            self.question_paste(text);
            return;
        }
        if self.permissions.is_empty() {
            if let Some(picker) = self.picker.as_mut() {
                picker.append_query(text);
                return;
            }
        }
        if self.transcript_focus
            || !self.permissions.is_empty()
            || self.dialog.is_some()
            || self.picker.is_some()
            || self.history_picker.is_some()
        {
            return;
        }
        if self.editor.text().len().saturating_add(text.len()) > 64 * 1024 {
            self.hint = "The pasted message would exceed 64 KiB; previous draft kept".into();
        } else {
            self.editor.insert_str(&crate::state::clean(
                &text.replace("\r\n", "\n").replace('\r', "\n"),
            ));
        }
        self.sync_slash();
    }

    pub fn sync_slash(&mut self) {
        self.slash.sync(
            self.editor.text(),
            self.editor.cursor(),
            !self.transcript_focus
                && self.permissions.is_empty()
                && !self.question_open()
                && self.dialog.is_none()
                && self.login.is_none()
                && self.picker.is_none()
                && self.history_picker.is_none(),
            self.demo,
            &self.remote_commands,
            self.command_support(),
        );
    }

    fn cancel_turn(&mut self) -> Action {
        self.permissions.clear();
        self.questions.clear();
        self.question_pending_area = ratatui::layout::Rect::default();
        self.replay_question_tail = None;
        if self.compacting() {
            if self.compaction.latest.as_ref().is_some_and(|status| {
                !status.active() && self.compaction_request_id.as_deref() == Some(&status.id)
            }) {
                self.hint = "Compaction ended; waiting for confirmation".into();
                return Action::None;
            }
            if self.compaction_cancelling {
                return Action::None;
            }
            self.compaction_cancelling = true;
            self.queue_paused = true;
            self.hint = "Cancelling context compaction…".into();
            return Action::Cancel;
        }
        if self.phase == Phase::Running {
            self.phase = Phase::Cancelling;
            self.hint = "Cancelling, waiting for tools to finish…".into();
            Action::Cancel
        } else if self.phase == Phase::Cancelling {
            self.hint = "Cancelling, waiting for tools to finish…".into();
            Action::None
        } else {
            self.hint = "No turn is running".into();
            Action::None
        }
    }

    fn execute_command(&mut self, item: slash::Item, args: &str) -> Action {
        if item.command == Command::Answer {
            if !args.is_empty() {
                self.hint = "Usage: /answer".into();
            } else {
                self.clear_editor();
                self.reopen_question();
            }
            return Action::None;
        }
        if item.command == Command::Login {
            return self.login_command(args);
        }
        if self.compacting()
            && matches!(
                item.command,
                Command::New
                    | Command::Remote
                    | Command::Resume
                    | Command::Model
                    | Command::Permissions
                    | Command::Compact
            )
        {
            self.hint = "Wait for context compaction to finish or cancel it first".into();
            return Action::None;
        }
        if item.command == Command::Heartbeat {
            if !args.is_empty() {
                self.hint = "Usage: /heartbeat".into();
                return Action::None;
            }
            self.clear_editor();
            return self.heartbeat_request(None);
        }
        if item.command == Command::Compact {
            return self.compaction_command(args);
        }
        if matches!(item.command, Command::Model | Command::Permissions) {
            return self.settings_command(
                if item.command == Command::Model {
                    "model"
                } else {
                    "permissions"
                },
                args,
            );
        }
        if item.command == Command::Resume {
            return self.resume_command(args);
        }
        if item.command != Command::Remote && !args.is_empty() {
            self.hint = format!("Usage: /{}", item.name);
            return Action::None;
        }
        if item.command == Command::New && self.has_pending_inputs() {
            self.hint = "Handle the queued messages before starting a new session".into();
            return Action::None;
        }
        if matches!(item.command, Command::New | Command::Remote) && self.phase != Phase::Ready {
            self.hint = "Wait for the turn to end or cancel it before running this command".into();
            return Action::None;
        }
        if item.command == Command::Remote && args.is_empty() {
            if let Some(hint) = item.input_hint {
                self.editor.set_text(&format!("/{} ", item.name));
                self.editor.set_cursor(self.editor.text().len());
                self.hint = hint;
                return Action::None;
            }
        }
        if item.command == Command::Remote
            && item.name.len().saturating_add(args.len()) + 2 > 64 * 1024
        {
            self.hint = "Message exceeds 64 KiB; shorten it to send".into();
            return Action::None;
        }
        self.clear_editor();
        self.hint = match self.phase {
            Phase::Running if self.demo => "Layout demo · type /approval to preview an approval",
            Phase::Running => "Working…",
            Phase::Cancelling => "Cancelling, waiting for tools to finish…",
            Phase::Connecting => "Connecting to the agent…",
            Phase::Setup => "Use /login to connect a model provider",
            Phase::Disconnected => "Agent connection closed",
            Phase::Ready => "Ready · / for commands",
        }
        .into();
        match item.command {
            Command::Help => {
                let list = slash::catalog(
                    self.demo,
                    &self.remote_commands,
                    false,
                    self.command_support(),
                )
                .iter()
                .map(|i| format!("/{:<10} {}", i.name, i.description))
                .collect::<Vec<_>>()
                .join("\n");
                self.dialog = Some(Dialog { title: "Commands and keys".into(), text: format!("{list}\n\n/clear = /new    /quit = /exit\n\nType / to filter commands; ↑↓ to select; Tab to complete; Enter to run\nEsc closes a panel, returns to the input or cancels an approval\nAlt+Enter inserts a newline; Tab switches between input and transcript\nPageUp / PageDown scroll the history; Ctrl+End jumps to the latest\nDrag to copy; across lines of a reply it copies the Markdown source\nShift+drag (Option in iTerm2) selects with the terminal instead\nCtrl+C: Cancel task or Run in background; Ctrl+D quits\nWhile a turn runs, Enter queues; Enter on an empty input sends now\n\nApprovals: ↑↓ or digits to select, Enter to confirm, Tab for details"), scroll: 0 });
                Action::None
            }
            Command::Status => {
                self.dialog = Some(Dialog { title: "Session".into(), text: format!("Workspace    {}\nModel        {}\nSession      {}\nStatus       {}\nEntries      {}\nPermissions  {}\n\nApproval options come from the agent; your choice is sent back to it.",
                    self.workspace, self.model, if self.demo { "demo session" } else { &self.session_id },
                    match self.phase { Phase::Ready => "ready", Phase::Setup => "login required", Phase::Running => "running", Phase::Cancelling => "cancelling", Phase::Connecting => "connecting", Phase::Disconnected => "disconnected" }, self.entries.len(), self.permission_mode()), scroll: 0 });
                Action::None
            }
            Command::New => {
                self.phase = Phase::Connecting;
                self.hint = "Starting a new session…".into();
                Action::NewSession
            }
            Command::Cancel => self.cancel_turn(),
            Command::Exit => Action::Quit,
            Command::Approval => {
                self.approval_visible = false;
                self.permissions
                    .push_back(crate::permission::Permission::demo());
                Action::None
            }
            Command::Remote => Action::Prompt(if args.is_empty() {
                format!("/{}", item.name)
            } else {
                format!("/{} {args}", item.name)
            }),
            Command::Resume
            | Command::Model
            | Command::Permissions
            | Command::Compact
            | Command::Login
            | Command::Answer
            | Command::Heartbeat => {
                unreachable!("session commands are handled before clearing the draft")
            }
        }
    }
}
