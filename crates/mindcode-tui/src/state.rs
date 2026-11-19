use crate::interaction::{Question, RunIdentity};
use crate::presentation::{TextArea, TextAreaState};
use agent_client_protocol as acp;
use ratatui::{layout::Rect, text::Line};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Instant,
};

pub(crate) struct Dialog {
    pub title: String,
    pub text: String,
    pub scroll: usize,
}

/// What Ctrl+C offers while a task runs: cancel it, or leave it running.
pub(crate) struct StopMenu {
    pub selected: usize,
    /// The choices are on screen, so Enter confirms what the user sees.
    pub visible: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Connecting,
    Setup,
    Ready,
    Running,
    Cancelling,
    Disconnected,
}

#[derive(Debug)]
pub(crate) struct ToolEntry {
    pub title: String,
    pub kind: acp::ToolKind,
    pub status: acp::ToolCallStatus,
    pub process_running: bool,
    /// Never ran; the agent reports such a call as failed.
    pub skipped: bool,
    pub input: String,
    pub output: String,
    pub elapsed_ms: Option<u64>,
    pub expanded: bool,
    pub input_diff: Option<DiffPreview>,
    pub content_diffs: Vec<DiffPreview>,
}

#[derive(Debug)]
pub(crate) struct DiffPreview {
    pub path: String,
    pub old: String,
    pub new: String,
    pub relative_lines: bool,
    pub truncated: bool,
}

#[derive(Debug)]
pub(crate) enum Entry {
    User(String),
    Assistant(String),
    Tool(ToolEntry),
    Notice(String),
    Compaction(crate::compaction::Status),
}

pub(crate) struct App {
    pub demo: bool,
    pub session_id: String,
    pub permissions: VecDeque<crate::permission::Permission>,
    /// Permission requests the agent closed before they arrived, by ID.
    withdrawn: HashSet<String>,
    pub questions: VecDeque<Question>,
    pub question_pending_area: Rect,
    pub question_echo_start: usize,
    pub replay_question_tail: Option<usize>,
    pub interactions: bool,
    pub load_session: bool,
    pub list_sessions: bool,
    pub login_supported: bool,
    pub login: Option<crate::login::Panel>,
    pub login_request_id: u64,
    pub login_open_url: Option<String>,
    pub heartbeat_pending: bool,
    pub compaction_supported: bool,
    pub compaction: crate::compaction::Tracker,
    pub compaction_pending: bool,
    pub compaction_request_id: Option<String>,
    pub compaction_cancelling: bool,
    pub compaction_started: Option<Instant>,
    pub history_picker: Option<crate::history::Picker>,
    pub history_request: u64,
    pub pending_resume: Option<String>,
    pub settings: Vec<crate::settings::Setting>,
    pub picker: Option<crate::settings::Picker>,
    pub pending_setting: Option<String>,
    pub run: Option<RunIdentity>,
    pub pending_steer: Option<String>,
    pub queued: VecDeque<crate::queue::PendingMessage>,
    pub next_input: u64,
    pub promote: Option<String>,
    pub queue_paused: bool,
    pub draft_needs_paint: bool,
    pub slash: crate::slash::Slash,
    pub remote_commands: Vec<acp::AvailableCommand>,
    pub dialog: Option<Dialog>,
    pub stop_menu: Option<StopMenu>,
    pub approval_visible: bool,
    pub workspace: String,
    pub model: String,
    pub context_usage: acp::UsageUpdate,
    pub phase: Phase,
    pub entries: Vec<Entry>,
    pub editor: TextArea,
    pub editor_state: TextAreaState,
    pub transcript_focus: bool,
    pub selected: usize,
    pub scroll: usize,
    pub follow: bool,
    pub unread: bool,
    pub transcript_area: Rect,
    pub popups: Vec<crate::popup::Region>,
    pub viewport_height: usize,
    pub transcript_padding: usize,
    pub row_ranges: Vec<std::ops::Range<usize>>,
    pub reveal_selection: bool,
    pub hint: String,
    pub started: Option<Instant>,
    pub revision: u64,
    pub rendered_revision: u64,
    pub rendered_width: usize,
    pub rendered: Vec<Line<'static>>,
    /// What each row of `rendered` shows.
    pub rendered_meta: Vec<crate::selection::RowMeta>,
    pub selection: Option<crate::selection::Selection>,
    /// Text a finished selection asks to put on the clipboard.
    pub copy_request: Option<String>,
    pub dirty_from: usize,
    tools: HashMap<String, usize>,
}

impl App {
    pub fn new(workspace: String) -> Self {
        let editor = TextArea::new();
        Self {
            demo: false,
            session_id: String::new(),
            permissions: VecDeque::new(),
            withdrawn: HashSet::new(),
            questions: VecDeque::new(),
            question_pending_area: Rect::default(),
            question_echo_start: 0,
            replay_question_tail: None,
            interactions: false,
            load_session: false,
            list_sessions: false,
            login_supported: false,
            login: None,
            login_request_id: 0,
            login_open_url: None,
            heartbeat_pending: false,
            compaction_supported: false,
            compaction: crate::compaction::Tracker::default(),
            compaction_pending: false,
            compaction_request_id: None,
            compaction_cancelling: false,
            compaction_started: None,
            history_picker: None,
            history_request: 0,
            pending_resume: None,
            settings: vec![],
            picker: None,
            pending_setting: None,
            run: None,
            pending_steer: None,
            queued: VecDeque::new(),
            next_input: 0,
            promote: None,
            queue_paused: false,
            draft_needs_paint: false,
            slash: crate::slash::Slash::default(),
            remote_commands: vec![],
            dialog: None,
            stop_menu: None,
            approval_visible: true,
            workspace,
            model: String::new(),
            context_usage: acp::UsageUpdate::new(0, 262_144),
            phase: Phase::Connecting,
            entries: vec![],
            editor,
            editor_state: TextAreaState::default(),
            transcript_focus: false,
            selected: 0,
            scroll: 0,
            follow: true,
            unread: false,
            transcript_area: Rect::default(),
            popups: vec![],
            viewport_height: 1,
            transcript_padding: 0,
            row_ranges: vec![],
            reveal_selection: false,
            hint: "Connecting to the agent…".into(),
            started: None,
            revision: 1,
            rendered_revision: 0,
            rendered_width: 0,
            rendered: vec![],
            rendered_meta: vec![],
            selection: None,
            copy_request: None,
            dirty_from: 0,
            tools: HashMap::new(),
        }
    }

    pub fn busy(&self) -> bool {
        self.compacting() || matches!(self.phase, Phase::Running | Phase::Cancelling)
    }

    pub fn new_session(&mut self, id: String, model: String) {
        self.heartbeat_pending = false;
        self.compaction_supported = false;
        self.compaction = crate::compaction::Tracker::default();
        self.compaction_pending = false;
        self.compaction_request_id = None;
        self.compaction_cancelling = false;
        self.compaction_started = None;
        self.queued.clear();
        self.promote = None;
        self.queue_paused = false;
        self.draft_needs_paint = false;
        self.history_picker = None;
        self.pending_resume = None;
        self.settings.clear();
        self.picker = None;
        self.pending_setting = None;
        self.permissions.clear();
        self.withdrawn.clear();
        self.questions.clear();
        self.question_pending_area = Rect::default();
        self.question_echo_start = 0;
        self.replay_question_tail = None;
        self.run = None;
        self.pending_steer = None;
        self.entries.clear();
        self.tools.clear();
        self.row_ranges.clear();
        self.rendered.clear();
        self.rendered_meta.clear();
        self.selection = None;
        self.copy_request = None;
        self.popups.clear();
        self.remote_commands.clear();
        self.dialog = None;
        self.session_id = id;
        self.model = model;
        self.context_usage = acp::UsageUpdate::new(0, 262_144);
        self.phase = Phase::Ready;
        self.transcript_focus = false;
        self.selected = 0;
        self.scroll = 0;
        self.follow = true;
        self.unread = false;
        self.started = None;
        self.hint = "New session · / for commands".into();
        self.changed();
        self.sync_slash();
    }

    pub fn activate(
        &mut self,
        id: String,
        model: String,
        load_session: bool,
        restored: bool,
        history: Vec<acp::SessionNotification>,
    ) {
        let resume_draft = self.pending_resume.take();
        self.load_session = load_session;
        self.new_session(id, model);
        if restored && resume_draft.as_deref() == Some(self.editor.text()) {
            self.clear_editor();
        }
        let mut previous = None;
        for notification in history {
            match notification.update {
                acp::SessionUpdate::UserMessageChunk(chunk) => {
                    self.replay_chunk(chunk, true, &mut previous)
                }
                acp::SessionUpdate::AgentMessageChunk(chunk) => {
                    self.replay_chunk(chunk, false, &mut previous)
                }
                update => {
                    previous = None;
                    self.update(update);
                }
            }
        }
        if restored {
            self.replay_question_tail = self
                .entries
                .len()
                .checked_sub(1)
                .filter(|index| matches!(self.entries[*index], Entry::Assistant(_)));
            self.hint = "Session restored · send a message to continue".into();
        }
    }

    pub fn session_error(&mut self, error: String) {
        self.pending_resume = None;
        if self.phase == Phase::Connecting {
            self.phase = Phase::Ready;
        }
        self.hint = format!(
            "Could not switch sessions; previous session kept: {}",
            clean(&error)
        );
    }

    fn replay_chunk(
        &mut self,
        chunk: acp::ContentChunk,
        user: bool,
        previous: &mut Option<(bool, bool, Option<u64>)>,
    ) {
        let acp::ContentBlock::Text(text) = chunk.content else {
            return;
        };
        let meta = chunk.meta.as_ref().and_then(|meta| meta.get("mindcode"));
        let index = meta
            .and_then(|meta| meta.get("messageIndex"))
            .and_then(|index| index.as_u64());
        let feedback = !user
            && meta
                .and_then(|meta| meta.get("kind"))
                .and_then(|kind| kind.as_str())
                == Some("completion_feedback");
        let identity = (user, feedback, index);
        if previous.as_ref() != Some(&identity) {
            self.entries.push(if user {
                Entry::User(String::new())
            } else if feedback {
                Entry::Notice(String::new())
            } else {
                Entry::Assistant(String::new())
            });
        }
        if let Some(Entry::User(content) | Entry::Assistant(content) | Entry::Notice(content)) =
            self.entries.last_mut()
        {
            content.push_str(&clean(&text.text));
        }
        *previous = Some(identity);
        self.changed_from(self.entries.len().saturating_sub(1));
    }

    pub fn command_support(&self) -> crate::slash::Support {
        crate::slash::Support {
            login: self.login_supported,
            answer: !self.questions.is_empty(),
            resume: self.load_session && self.list_sessions,
            model: self.setting("model").is_some(),
            permissions: self.setting("permissions").is_some(),
            compact: self.compaction_supported,
            heartbeat: self.setting("heartbeat").is_some(),
        }
    }

    pub fn request_permission(&mut self, permission: crate::permission::Permission) {
        // The agent may have withdrawn the request while it was on its way.
        let ended = self.tools.get(&permission.tool_call_id).is_some_and(|i| {
            matches!(&self.entries[*i], Entry::Tool(tool) if matches!(
                tool.status,
                acp::ToolCallStatus::Completed | acp::ToolCallStatus::Failed
            ))
        });
        let withdrawn = permission
            .request_id
            .as_ref()
            .is_some_and(|id| self.withdrawn.remove(id));
        if self.phase == Phase::Running
            && !ended
            && !withdrawn
            && !permission.is_closed()
            && self.permissions.len() < 16
        {
            if self.permissions.is_empty() {
                self.approval_visible = false;
            }
            if let Some(question) = self.questions.front_mut() {
                question.visible = false;
            }
            self.permissions.push_back(permission);
        }
        self.sync_slash();
    }

    /// The agent says that a request needs no answer any more: another
    /// client decided it, it timed out or it was withdrawn.
    pub fn permission_closed(&mut self, request_id: String) {
        if !self.close_approvals(|p| p.request_id.as_deref() == Some(&request_id)) {
            // The request itself is still on its way.
            self.withdrawn.insert(request_id);
        }
    }

    /// Closes the approvals that are `over` and tells whether there were any.
    fn close_approvals(&mut self, over: impl Fn(&crate::permission::Permission) -> bool) -> bool {
        let pending = self.permissions.len();
        if self.permissions.front().is_some_and(&over) {
            self.approval_visible = false;
        }
        self.permissions.retain(|p| !over(p));
        let closed = self.permissions.len() < pending;
        if closed {
            // A key meant for the approval must not act on what replaces it.
            self.draft_needs_paint = true;
        }
        closed
    }

    pub fn begin_background(&mut self) {
        self.picker = None;
        self.history_picker = None;
        self.phase = Phase::Running;
        self.started = Some(Instant::now());
        self.hint = "Handling background command results…".into();
        self.changed();
    }

    pub fn set_run(&mut self, run: Option<RunIdentity>) {
        if self.run != run {
            self.questions.clear();
            self.question_echo_start = self.entries.len();
        }
        if run.is_none() {
            self.replay_question_tail = None;
        }
        self.run = run;
        self.sync_slash();
    }

    pub fn can_steer(&self) -> bool {
        !self.compacting()
            && self.interactions
            && self.phase == Phase::Running
            && self.run.is_some()
    }

    pub fn push(&mut self, entry: Entry) {
        let index = self.entries.len();
        self.entries.push(entry);
        self.changed_from(index);
    }

    fn changed(&mut self) {
        self.changed_from(0);
    }

    pub(super) fn changed_from(&mut self, index: usize) {
        self.dirty_from = self.dirty_from.min(index);
        self.revision = self.revision.wrapping_add(1);
        if !self.follow {
            self.unread = true;
        }
    }

    pub fn begin(&mut self, prompt: String) {
        self.picker = None;
        self.pending_steer = None;
        self.push(Entry::User(prompt));
        self.phase = Phase::Running;
        self.started = Some(Instant::now());
        self.hint = "Working…".into();
        self.follow = true;
        self.unread = false;
    }

    pub fn update(&mut self, update: acp::SessionUpdate) {
        let mut changed = self.entries.len();
        match update {
            acp::SessionUpdate::UsageUpdate(usage) => {
                self.context_usage = usage;
                return;
            }
            acp::SessionUpdate::ConfigOptionUpdate(update) => {
                if self.pending_setting.is_none() {
                    self.apply_settings(update.config_options);
                }
                return;
            }
            acp::SessionUpdate::AvailableCommandsUpdate(update) => {
                self.remote_commands = update.available_commands.into_iter().take(128).collect();
                self.sync_slash();
                return;
            }
            acp::SessionUpdate::UserMessageChunk(chunk) => {
                if let acp::ContentBlock::Text(text) = chunk.content {
                    let text = clean(&text.text);
                    let input_id = chunk
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("mindcode"))
                        .and_then(|meta| meta.get("inputId"))
                        .and_then(|id| id.as_str());
                    if let Some(input_id) = input_id {
                        self.delivered(input_id);
                        self.entries.push(Entry::User(text));
                    } else if let Some(Entry::User(existing)) = self.entries.last_mut() {
                        existing.push_str(&text);
                        changed = self.entries.len() - 1;
                    } else {
                        self.entries.push(Entry::User(text));
                    }
                }
            }
            acp::SessionUpdate::AgentMessageChunk(chunk) => {
                if let acp::ContentBlock::Text(text) = chunk.content {
                    let text = clean(&text.text);
                    if let Some(Entry::Assistant(existing)) = self.entries.last_mut() {
                        existing.push_str(&text);
                        changed = self.entries.len() - 1;
                    } else {
                        self.entries.push(Entry::Assistant(text));
                    }
                }
            }
            acp::SessionUpdate::ToolCall(call) => {
                let id = call.tool_call_id.to_string();
                let entry = ToolEntry {
                    title: clean(&call.title),
                    kind: call.kind,
                    status: call.status,
                    process_running: call
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("mindcode"))
                        .and_then(|meta| meta.get("processRunning"))
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                    skipped: call
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("mindcode"))
                        .and_then(|meta| meta.get("skipped"))
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                    input: preview(call.raw_input.as_ref()),
                    output: tool_content(&call.content, call.raw_output.as_ref()),
                    elapsed_ms: None,
                    expanded: false,
                    input_diff: input_diff(call.raw_input.as_ref()),
                    content_diffs: content_diffs(&call.content),
                };
                if let Some(index) = self.tools.get(&id).copied() {
                    changed = index;
                    if let Entry::Tool(old) = &mut self.entries[index] {
                        let expanded = old.expanded;
                        *old = entry;
                        old.expanded = expanded;
                    }
                } else {
                    self.tools.insert(id, self.entries.len());
                    self.entries.push(Entry::Tool(entry));
                }
            }
            acp::SessionUpdate::ToolCallUpdate(update) => {
                if matches!(
                    update.fields.status,
                    Some(acp::ToolCallStatus::Completed | acp::ToolCallStatus::Failed)
                ) {
                    // A tool call that has ended has nothing left to approve.
                    let ended = update.tool_call_id.to_string();
                    self.close_approvals(|p| p.tool_call_id == ended);
                }
                if let Some(index) = self.tools.get(&update.tool_call_id.to_string()) {
                    changed = *index;
                    if let Entry::Tool(entry) = &mut self.entries[*index] {
                        if let Some(running) = update
                            .meta
                            .as_ref()
                            .and_then(|meta| meta.get("mindcode"))
                            .and_then(|meta| meta.get("processRunning"))
                            .and_then(|value| value.as_bool())
                        {
                            entry.process_running = running;
                        }
                        if let Some(skipped) = update
                            .meta
                            .as_ref()
                            .and_then(|meta| meta.get("mindcode"))
                            .and_then(|meta| meta.get("skipped"))
                            .and_then(|value| value.as_bool())
                        {
                            entry.skipped = skipped;
                        }
                        let fields = update.fields;
                        if let Some(title) = fields.title {
                            entry.title = clean(&title);
                        }
                        if let Some(status) = fields.status {
                            entry.status = status;
                        }
                        if let Some(kind) = fields.kind {
                            entry.kind = kind;
                        }
                        if let Some(input) = fields.raw_input {
                            entry.input = preview(Some(&input));
                            entry.input_diff = input_diff(Some(&input));
                        }
                        if let Some(content) = &fields.content {
                            entry.content_diffs = content_diffs(content);
                        }
                        if fields.content.is_some() || fields.raw_output.is_some() {
                            entry.output = tool_content(
                                fields.content.as_deref().unwrap_or_default(),
                                fields.raw_output.as_ref(),
                            );
                        }
                        if let Some(ms) = update
                            .meta
                            .as_ref()
                            .and_then(|m| m.get("mindcode"))
                            .and_then(|m| m.get("elapsedMs"))
                            .and_then(|v| v.as_u64())
                        {
                            entry.elapsed_ms = Some(ms);
                        }
                    }
                }
            }
            _ => {}
        }
        self.changed_from(changed);
    }

    pub fn finish(&mut self, result: Result<acp::PromptResponse, String>) {
        self.permissions.clear();
        self.questions.clear();
        self.question_pending_area = Rect::default();
        self.replay_question_tail = None;
        self.run = None;
        self.phase = Phase::Ready;
        self.queue_paused =
            !matches!(&result, Ok(response) if response.stop_reason == acp::StopReason::EndTurn);
        self.hint = match result {
            Ok(response) => match response.stop_reason {
                acp::StopReason::EndTurn => "Turn complete".into(),
                acp::StopReason::Cancelled => {
                    self.push(Entry::Notice(
                        "Turn cancelled; the output is incomplete".into(),
                    ));
                    "Cancelled; tools have finished".into()
                }
                other => format!("Turn did not complete: {other:?}"),
            },
            Err(error) => {
                self.push(Entry::Notice(clean(&error)));
                "Turn failed".into()
            }
        };
        if self.queue_paused && !self.queued.is_empty() {
            self.hint.push_str(" · queue paused, press Enter to resume");
        }
        self.stop_open_tools("The turn ended before this tool reported a result");
        self.started = None;
        self.changed();
    }

    pub fn disconnect(&mut self, message: String) {
        self.login = None;
        self.login_open_url = None;
        if self.compacting() {
            self.push(Entry::Notice(
                "Compaction outcome unknown; reconnect to inspect the session before retrying"
                    .into(),
            ));
        }
        self.compaction_pending = false;
        self.compaction = crate::compaction::Tracker::default();
        self.compaction_started = None;
        self.promote = None;
        self.queue_paused = true;
        for input in &mut self.queued {
            input.delivery = match input.delivery {
                crate::queue::Delivery::Queued => crate::queue::Delivery::Failed,
                crate::queue::Delivery::Sending => crate::queue::Delivery::Unknown,
                other => other,
            };
        }
        self.history_picker = None;
        self.pending_resume = None;
        self.pending_setting = None;
        self.picker = None;
        self.permissions.clear();
        self.questions.clear();
        self.question_pending_area = Rect::default();
        self.replay_question_tail = None;
        self.run = None;
        self.pending_steer = None;
        self.phase = Phase::Disconnected;
        self.hint = "Agent disconnected · Ctrl+D to quit".into();
        self.push(Entry::Notice(clean(&message)));
        self.stop_open_tools("Connection lost; the outcome is unknown");
        self.changed();
    }

    fn stop_open_tools(&mut self, message: &str) {
        for entry in &mut self.entries {
            if let Entry::Tool(tool) = entry {
                if (!tool.process_running || self.phase == Phase::Disconnected)
                    && matches!(
                        tool.status,
                        acp::ToolCallStatus::Pending | acp::ToolCallStatus::InProgress
                    )
                {
                    tool.process_running = false;
                    tool.status = acp::ToolCallStatus::Failed;
                    tool.output = message.into();
                }
            }
        }
    }

    pub fn page(&mut self, down: bool) {
        let step = self.viewport_height.saturating_sub(2).max(1);
        let max = self
            .row_ranges
            .last()
            .map_or(0, |r| r.end)
            .saturating_add(self.transcript_padding)
            .saturating_sub(self.viewport_height);
        self.scroll = if down {
            self.scroll.saturating_add(step).min(max)
        } else {
            self.scroll.saturating_sub(step)
        };
        self.follow = down && self.scroll == max;
        if self.follow {
            self.unread = false;
        }
    }

    pub fn select(&mut self, down: bool) {
        self.selected = if down {
            (self.selected + 1).min(self.entries.len().saturating_sub(1))
        } else {
            self.selected.saturating_sub(1)
        };
        self.follow = false;
        self.reveal_selection = true;
    }

    pub fn expand(&mut self, expanded: Option<bool>) {
        if let Some(Entry::Tool(tool)) = self.entries.get_mut(self.selected) {
            tool.expanded = expanded.unwrap_or(!tool.expanded);
            self.reveal_selection = true;
            self.dirty_from = self.dirty_from.min(self.selected);
            self.revision = self.revision.wrapping_add(1);
        }
    }
}

pub(crate) fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .replace('\t', "    ")
}

pub(crate) fn limited(text: &str) -> String {
    let mut result: String = text.chars().take(16_384).collect();
    if result.len() < text.len() {
        result.push_str("\n… output truncated");
    }
    result
}

pub(crate) fn preview(value: Option<&serde_json::Value>) -> String {
    value
        .map(|value| {
            limited(&clean(
                &serde_json::to_string_pretty(value).unwrap_or_default(),
            ))
        })
        .unwrap_or_default()
}

fn tool_content(content: &[acp::ToolCallContent], raw: Option<&serde_json::Value>) -> String {
    let mut texts = Vec::new();
    for content in content {
        if let acp::ToolCallContent::Content(content) = content {
            if let acp::ContentBlock::Text(text) = &content.content {
                texts.push(text.text.as_str());
            }
        }
    }
    if texts.is_empty() {
        let Some(raw) = raw else {
            return String::new();
        };
        if raw.is_null() {
            return String::new();
        }
        let data = raw.get("data").unwrap_or(raw);
        if let Some(text) = data.get("content").and_then(|v| v.as_str()) {
            limited(&clean(text))
        } else if data.get("output").is_some()
            || data.get("stdout").is_some()
            || data.get("stderr").is_some()
        {
            let mut text = data
                .get("output")
                .or_else(|| data.get("stdout"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            if let Some(stderr) = data
                .get("stderr")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                text.push_str(&format!("\nstderr:\n{stderr}"));
            }
            if let Some(code) = data.get("exit_code").filter(|code| !code.is_null()) {
                text.push_str(&format!("\nexit: {code}"));
            }
            if let Some(signal) = data.get("signal").and_then(|value| value.as_str()) {
                text.push_str(&format!("\nsignal: {signal}"));
            }
            if data.get("truncated").and_then(|v| v.as_bool()) == Some(true)
                || data
                    .get("omitted_bytes")
                    .and_then(|v| v.as_u64())
                    .is_some_and(|bytes| bytes > 0)
            {
                text.push_str("\n… output truncated");
            }
            limited(&clean(&text))
        } else if let Some(message) = data.get("message").and_then(|v| v.as_str()) {
            let code = data.get("code").and_then(|v| v.as_str());
            limited(&clean(&code.map_or_else(
                || message.to_owned(),
                |code| format!("{code}: {message}"),
            )))
        } else {
            preview(Some(data))
        }
    } else {
        limited(&clean(&texts.join("\n")))
    }
}

fn diff_preview(path: &str, old: &str, new: &str, relative_lines: bool) -> DiffPreview {
    DiffPreview {
        path: clean(path),
        old: clean(&old.chars().take(16_384).collect::<String>()),
        new: clean(&new.chars().take(16_384).collect::<String>()),
        relative_lines,
        truncated: old.chars().count() > 16_384 || new.chars().count() > 16_384,
    }
}

pub(crate) fn input_diff(raw: Option<&serde_json::Value>) -> Option<DiffPreview> {
    let raw = raw?;
    Some(diff_preview(
        raw.get("path").and_then(|v| v.as_str()).unwrap_or_default(),
        raw.get("old_text")?.as_str()?,
        raw.get("new_text")?.as_str()?,
        true,
    ))
}

pub(crate) fn content_diffs(content: &[acp::ToolCallContent]) -> Vec<DiffPreview> {
    content
        .iter()
        .filter_map(|content| match content {
            acp::ToolCallContent::Diff(diff) => Some(diff_preview(
                &diff.path.to_string_lossy(),
                diff.old_text.as_deref().unwrap_or_default(),
                &diff.new_text,
                false,
            )),
            _ => None,
        })
        .collect()
}

pub(crate) fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}
