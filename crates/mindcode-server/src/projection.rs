//! What clients are shown: session events turned into ACP `session/update`
//! payloads, live and when a stored conversation is replayed.

use agent_client_protocol as acp;
use mindcode_core::{EventKind, ExecutionStatus, Message, Observation, Role};
use mindcode_session::ConversationNotice;
use mindcode_tools::ProcessUpdate;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Who an update is meant for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Audience {
    All,
    /// Everyone but the client whose prompt is being answered: it typed this.
    Watchers,
    /// Everyone who is not asked the question through `_mindcode/ask_user`.
    Unasked,
}

pub(crate) struct Out {
    pub audience: Audience,
    pub update: acp::SessionUpdate,
}

pub(crate) fn meta(value: Value) -> acp::Meta {
    let mut meta = acp::Meta::new();
    meta.insert("mindcode".into(), value);
    meta
}

fn kind(tool: &str) -> acp::ToolKind {
    match tool {
        "read" => acp::ToolKind::Read,
        "write" | "edit" => acp::ToolKind::Edit,
        "command" | "write_stdin" | "close_stdin" | "kill_session" => acp::ToolKind::Execute,
        _ => acp::ToolKind::Other,
    }
}

/// The tool and what it works on, on one line.
pub(crate) fn title(tool: &str, arguments: &Value) -> String {
    let subject = if tool == "skill_read" {
        arguments.get("skill").and_then(Value::as_str)
    } else {
        ["path", "command", "session_id", "target", "task"]
            .iter()
            .find_map(|key| arguments.get(key).and_then(Value::as_str))
    }
    .and_then(|subject| subject.lines().next())
    .unwrap_or_default();
    let mut title = format!("{tool} {subject}").trim_end().to_string();
    if title.chars().count() > 120 {
        title = title.chars().take(119).chain(['…']).collect();
    }
    title
}

pub(crate) fn tool_call(id: &str, tool: &str, arguments: &Value) -> acp::ToolCall {
    acp::ToolCall::new(id.to_string(), title(tool, arguments))
        .kind(kind(tool))
        .raw_input(arguments.clone())
}

/// A result the way clients read it: the tool's own value when it worked,
/// otherwise the error.
fn output(ok: bool, result: &Value, error: Option<&Value>) -> Value {
    match error {
        Some(error) if !ok => json!({"code": error["code"], "message": error["message"]}),
        _ => result.clone(),
    }
}

fn status(ok: bool) -> acp::ToolCallStatus {
    if ok {
        acp::ToolCallStatus::Completed
    } else {
        acp::ToolCallStatus::Failed
    }
}

fn process_status(result: &Value) -> acp::ToolCallStatus {
    if result["state"] == "running" {
        acp::ToolCallStatus::InProgress
    } else {
        status(result["exit_code"] == 0)
    }
}

fn finished(observation: &Observation) -> (acp::ToolCallStatus, Value) {
    let error = observation
        .error
        .as_ref()
        .map(|error| json!({"code": error.code, "message": error.message}));
    let result = output(observation.ok, &observation.result, error.as_ref());
    let status = if observation.action.name == "command" && result.get("state").is_some() {
        process_status(&result)
    } else {
        status(observation.ok)
    };
    (status, result)
}

fn chunk(text: impl Into<String>, index: Option<usize>) -> acp::ContentChunk {
    let chunk = acp::ContentChunk::new(text.into().into());
    match index {
        Some(index) => chunk.meta(meta(json!({"messageIndex": index}))),
        None => chunk,
    }
}

fn spoken(message: &Message) -> bool {
    message.control.is_none() && !message.content.is_empty()
}

/// The conversation as clients see it, kept in step with the session.
#[derive(Default)]
pub(crate) struct View {
    started_processes: HashSet<String>,
    processes: HashMap<String, Value>,
    rollout: Vec<Message>,
    notices: Vec<ConversationNotice>,
    /// Text of the assistant message in the making that clients already have.
    streamed: String,
    /// Text of a finished message that was not streamed. Whether it is a
    /// question is only known from what follows.
    held: Option<String>,
    /// The last thing shown was assistant text.
    speaking: bool,
    /// Tool calls decided on but not yet part of the conversation.
    open: Vec<acp::ToolCall>,
}

impl View {
    pub fn new(rollout: Vec<Message>) -> Self {
        let mut view = Self::default();
        for message in rollout {
            view.remember_process(&message);
            view.rollout.push(message);
        }
        view
    }

    pub fn set_notices(&mut self, notices: Vec<ConversationNotice>) {
        self.notices = notices;
    }

    pub fn remember_notice(&mut self, notice: ConversationNotice) {
        self.notices.push(notice);
    }

    fn remember_process(&mut self, message: &Message) {
        if message.control.is_none() {
            return;
        }
        let Ok(notice) = serde_json::from_str::<Value>(&message.content) else {
            return;
        };
        if notice["type"] != "process_update" {
            return;
        }
        let Some(body) = notice["body"]
            .as_str()
            .and_then(|body| serde_json::from_str::<Value>(body).ok())
        else {
            return;
        };
        if let Some(id) = body["action_id"].as_str() {
            self.processes.insert(id.into(), body["result"].clone());
        }
    }

    pub fn process_started(&self, id: &str) -> bool {
        self.started_processes.contains(id)
    }

    pub fn process(&mut self, update: &ProcessUpdate) -> Vec<Out> {
        let id = &update.source.action.id;
        if self.processes.get(id).is_some_and(|latest| {
            latest["state"] != "running" && !update.finished
                || latest["cursor_end"].as_u64() > update.result["cursor_end"].as_u64()
        }) {
            return Vec::new();
        }
        self.processes.insert(id.clone(), update.result.clone());
        let status = if update.finished {
            process_status(&update.result)
        } else {
            acp::ToolCallStatus::InProgress
        };
        let details = json!({"processRunning": !update.finished});
        if let Some(call) = self
            .open
            .iter_mut()
            .find(|call| call.tool_call_id.0.as_ref() == id)
        {
            call.meta = Some(meta(details.clone()));
        }
        vec![self.progress(
            id,
            acp::ToolCallUpdateFields::new()
                .status(status)
                .raw_output(update.result.clone()),
            Some(details),
        )]
    }

    fn say(&mut self, text: &str, audience: Audience) -> Out {
        // Consecutive assistant messages would otherwise run together.
        let gap = if self.speaking && self.streamed.is_empty() {
            "\n\n"
        } else {
            ""
        };
        self.speaking = true;
        Out {
            audience,
            update: acp::SessionUpdate::AgentMessageChunk(chunk(format!("{gap}{text}"), None)),
        }
    }

    /// Something the server itself has to say; it is not part of the conversation.
    pub fn notice(&mut self, text: &str) -> Out {
        self.say(text, Audience::All)
    }

    fn release(&mut self, audience: Audience) -> Vec<Out> {
        match self.held.take() {
            Some(text) => vec![self.say(&text, audience)],
            None => Vec::new(),
        }
    }

    /// A message joined the conversation.
    pub fn message(&mut self, message: Message, input_id: Option<&str>) -> Vec<Out> {
        self.remember_process(&message);
        let mut out = self.release(Audience::All);
        match message.role {
            Role::User if spoken(&message) => {
                self.speaking = false;
                let mut content = chunk(&message.content, None);
                if let Some(input_id) = input_id {
                    content.meta = Some(meta(json!({"inputId": input_id})));
                }
                out.push(Out {
                    audience: if input_id.is_some() {
                        Audience::All
                    } else {
                        Audience::Watchers
                    },
                    update: acp::SessionUpdate::UserMessageChunk(content),
                });
            }
            Role::Assistant => {
                if spoken(&message) {
                    let unsent = message
                        .content
                        .strip_prefix(&self.streamed)
                        .unwrap_or_default();
                    if !unsent.is_empty() {
                        self.held = Some(unsent.trim_start_matches('\n').to_string());
                    }
                }
                self.streamed.clear();
                if !message.tool_calls.is_empty() {
                    self.open.clear();
                }
            }
            _ => {}
        }
        self.rollout.push(message);
        out
    }

    /// Something happened inside the active Run.
    pub fn event(&mut self, event: &EventKind) -> Vec<Out> {
        let mut out = match event {
            // Unstreamed text right before a question is the question.
            EventKind::UserInputRequested { .. } => return self.release(Audience::Unasked),
            EventKind::TextDelta { .. }
            | EventKind::DecisionCreated { .. }
            | EventKind::ActionStarted { .. }
            | EventKind::ObservationCreated { .. } => self.release(Audience::All),
            // Nothing a client is shown; what is held back stays so.
            _ => return Vec::new(),
        };
        let all = |update| Out {
            audience: Audience::All,
            update,
        };
        match event {
            EventKind::TextDelta { delta } if !delta.is_empty() => {
                out.push(self.say(delta, Audience::All));
                self.streamed.push_str(delta);
            }
            EventKind::DecisionCreated { actions, .. } => {
                for action in actions {
                    let call = tool_call(&action.id, &action.name, &action.arguments);
                    self.open.push(call.clone());
                    out.push(all(acp::SessionUpdate::ToolCall(call)));
                }
                self.speaking &= actions.is_empty();
            }
            EventKind::ActionStarted {
                action_id, name, ..
            } => {
                if name == "command" {
                    self.started_processes.insert(action_id.clone());
                }
                let fields =
                    acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::InProgress);
                out.push(self.progress(action_id, fields, None));
            }
            EventKind::ObservationCreated { observation, .. } => {
                let (mut status, mut output) = finished(observation);
                let command = observation.action.name == "command";
                if command {
                    if let Some(latest) = self.processes.get(&observation.action.id) {
                        if latest["state"] != "running"
                            || (output["state"] == "running"
                                && latest["cursor_end"].as_u64() >= output["cursor_end"].as_u64())
                        {
                            output = latest.clone();
                            status = process_status(&output);
                        }
                    }
                    if output.get("state").is_some() {
                        self.processes
                            .insert(observation.action.id.clone(), output.clone());
                    }
                }
                let running = command && output["state"] == "running";
                let fields = acp::ToolCallUpdateFields::new()
                    .status(status)
                    .raw_output(output);
                let mut details =
                    json!({"elapsedMs": observation.elapsed_ms, "processRunning": running});
                // ACP knows no status for a call that never ran.
                if observation.status == ExecutionStatus::Deferred {
                    details["skipped"] = json!(true);
                }
                out.push(self.progress(&observation.action.id, fields, Some(details)));
            }
            _ => {}
        }
        out
    }

    fn progress(
        &mut self,
        id: &str,
        fields: acp::ToolCallUpdateFields,
        details: Option<Value>,
    ) -> Out {
        if let Some(call) = self
            .open
            .iter_mut()
            .find(|call| call.tool_call_id.0.as_ref() == id)
        {
            call.update(fields.clone());
        }
        Out {
            audience: Audience::All,
            update: acp::SessionUpdate::ToolCallUpdate(
                acp::ToolCallUpdate::new(id.to_string(), fields).meta(details.map(meta)),
            ),
        }
    }

    /// Whether clients have been shown this tool call of the batch under way.
    pub fn shows(&self, id: &str) -> bool {
        self.open
            .iter()
            .any(|call| call.tool_call_id.0.as_ref() == id)
    }

    /// The Run is over; nothing that was held back is a question.
    pub fn run_ended(&mut self) -> Vec<Out> {
        self.streamed.clear();
        self.open.clear();
        self.release(Audience::All)
    }

    fn replay_notices(&self, after: usize, updates: &mut Vec<acp::SessionUpdate>) {
        for (index, notice) in self
            .notices
            .iter()
            .enumerate()
            .filter(|(_, n)| n.after == after)
        {
            let notice_chunk = chunk(&notice.text, None).meta(meta(json!({
                "kind": "completion_feedback", "noticeIndex": index,
                "messageIndex": self.rollout.len() + index,
            })));
            updates.push(acp::SessionUpdate::AgentMessageChunk(notice_chunk));
        }
    }

    /// Everything a client that joins now has missed.
    pub fn replay(&self) -> Vec<acp::SessionUpdate> {
        let results: HashMap<&str, Value> = self
            .rollout
            .iter()
            .filter(|message| message.role == Role::Tool)
            .filter_map(|message| {
                let body = serde_json::from_str(&message.content).ok()?;
                Some((message.tool_call_id.as_deref()?, body))
            })
            .collect();
        let mut updates = Vec::new();
        for (index, message) in self.rollout.iter().enumerate() {
            self.replay_notices(index, &mut updates);
            match message.role {
                Role::User if spoken(message) => updates.push(
                    acp::SessionUpdate::UserMessageChunk(chunk(&message.content, Some(index))),
                ),
                Role::Assistant => {
                    if spoken(message) {
                        updates.push(acp::SessionUpdate::AgentMessageChunk(chunk(
                            &message.content,
                            Some(index),
                        )));
                    }
                    for call in &message.tool_calls {
                        let shown = tool_call(&call.id, &call.name, &call.arguments);
                        if let Some(result) = self.processes.get(&call.id) {
                            updates.push(acp::SessionUpdate::ToolCall(
                                shown
                                    .status(process_status(result))
                                    .raw_output(result.clone())
                                    .meta(meta(
                                        json!({"processRunning": result["state"] == "running"}),
                                    )),
                            ));
                            continue;
                        }
                        updates.push(acp::SessionUpdate::ToolCall(
                            match results.get(call.id.as_str()) {
                                Some(body) => {
                                    let ok = body["ok"].as_bool().unwrap_or(false);
                                    let skipped = (body["status"] == "deferred")
                                        .then(|| meta(json!({"skipped": true})));
                                    shown
                                        .status(status(ok))
                                        .raw_output(output(ok, &body["result"], body.get("error")))
                                        .meta(skipped)
                                }
                                None => shown.status(acp::ToolCallStatus::Completed),
                            },
                        ));
                    }
                }
                _ => {}
            }
        }
        self.replay_notices(self.rollout.len(), &mut updates);
        let partial = [self.streamed.as_str(), self.held.as_deref().unwrap_or("")].concat();
        if !partial.is_empty() {
            updates.push(acp::SessionUpdate::AgentMessageChunk(chunk(partial, None)));
        }
        updates.extend(self.open.iter().cloned().map(acp::SessionUpdate::ToolCall));
        updates
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_core::{
        ActionRequest, AgentError, AgentState, ControlKind, ErrorCode, Evidence, ExecOutcome,
        ToolCall, Usage,
    };

    fn wire(out: &[Out]) -> Vec<(Audience, Value)> {
        out.iter()
            .map(|out| (out.audience, serde_json::to_value(&out.update).unwrap()))
            .collect()
    }

    fn text(update: &Value) -> &str {
        update["content"]["text"].as_str().unwrap()
    }

    fn action(id: &str, name: &str, arguments: Value) -> ActionRequest {
        ActionRequest {
            id: id.into(),
            name: name.into(),
            arguments,
            concurrency_key: None,
        }
    }

    fn observed(action: ActionRequest, outcome: ExecOutcome) -> (EventKind, Message) {
        let observation = Observation::executed(action, outcome, 7);
        let evidence = Evidence::from_observation("run", "batch", &observation);
        let message = observation.tool_message(&evidence);
        let event = EventKind::ObservationCreated {
            batch_id: "batch".into(),
            observation,
            evidence,
        };
        (event, message)
    }

    #[test]
    fn titles_name_the_tool_and_its_subject() {
        assert_eq!(title("read", &json!({"path": "src/a.rs"})), "read src/a.rs");
        assert_eq!(
            title("command", &json!({"command": "cargo test\necho done"})),
            "command cargo test"
        );
        assert_eq!(title("skill_read", &json!({"name": "x"})), "skill_read");
        let followup = json!({"target": "a1", "instruction": "go on"});
        assert_eq!(title("followup_task", &followup), "followup_task a1");
        let spawn = json!({"name": "writer", "task": "write the docs\nand more"});
        assert_eq!(title("spawn_agent", &spawn), "spawn_agent write the docs");
        let long = title("command", &json!({"command": "x".repeat(300)}));
        assert_eq!(long.chars().count(), 120);
    }

    #[test]
    fn identified_input_is_echoed_to_its_sender_only_when_delivered() {
        let mut view = View::default();
        let updates = wire(&view.message(Message::user("follow up"), Some("input-1")));
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, Audience::All);
        assert_eq!(updates[0].1["_meta"]["mindcode"]["inputId"], "input-1");
        assert_eq!(text(&updates[0].1), "follow up");
        assert_eq!(view.replay().len(), 1);
    }

    #[test]
    fn a_turn_is_shown_as_it_happens() {
        let mut view = View::new(Vec::new());
        let typed = wire(&view.message(Message::user("fix it"), None));
        assert_eq!(typed[0].0, Audience::Watchers);
        assert_eq!(typed[0].1["sessionUpdate"], "user_message_chunk");

        let first = wire(&view.event(&EventKind::TextDelta {
            delta: "Reading".into(),
        }));
        let second = wire(&view.event(&EventKind::TextDelta {
            delta: " the file.".into(),
        }));
        assert_eq!(
            (text(&first[0].1), text(&second[0].1)),
            ("Reading", " the file.")
        );

        let read = action("c1", "read", json!({"path": "a.rs"}));
        let edit = action("c2", "edit", json!({"path": "a.rs"}));
        let decided = wire(&view.event(&EventKind::DecisionCreated {
            step: 1,
            decision: "actions".into(),
            batch_id: Some("batch".into()),
            actions: vec![read.clone(), edit.clone()],
            usage: Usage::default(),
        }));
        assert_eq!(decided.len(), 2);
        assert_eq!(decided[0].1["sessionUpdate"], "tool_call");
        assert_eq!(
            (
                &decided[0].1["toolCallId"],
                &decided[0].1["title"],
                &decided[0].1["kind"]
            ),
            (&json!("c1"), &json!("read a.rs"), &json!("read"))
        );
        assert_eq!(decided[1].1["kind"], "edit");

        let started = wire(&view.event(&EventKind::ActionStarted {
            action_id: "c1".into(),
            name: "read".into(),
            risk: mindcode_core::Risk::ReadOnly,
        }));
        assert_eq!(started[0].1["status"], "in_progress");

        let (done, read_result) = observed(read, ExecOutcome::ok(json!({"content": "fn a() {}"})));
        let done = wire(&view.event(&done));
        assert_eq!(
            (&done[0].1["status"], &done[0].1["rawOutput"]),
            (&json!("completed"), &json!({"content": "fn a() {}"}))
        );
        assert_eq!(done[0].1["_meta"]["mindcode"]["elapsedMs"], 7);
        let denied = AgentError::new(ErrorCode::ActionRejected, "not allowed");
        let (failed, edit_result) = observed(edit, ExecOutcome::fail(denied));
        let failed = wire(&view.event(&failed));
        assert_eq!(failed[0].1["status"], "failed");
        assert_eq!(failed[0].1["rawOutput"]["message"], "not allowed");

        // A client joining now sees the turn so far, tools included.
        let joined: Vec<Value> = view
            .replay()
            .iter()
            .map(|update| serde_json::to_value(update).unwrap())
            .collect();
        assert_eq!(joined.len(), 4);
        assert_eq!(text(&joined[1]), "Reading the file.");
        assert_eq!(
            (&joined[2]["status"], &joined[3]["status"]),
            (&json!("completed"), &json!("failed"))
        );

        // The messages of the batch add nothing: all of it was shown already.
        let calls = vec![
            ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: json!({"path": "a.rs"}),
            },
            ToolCall {
                id: "c2".into(),
                name: "edit".into(),
                arguments: json!({"path": "a.rs"}),
            },
        ];
        for message in [
            Message::assistant_tool_calls("Reading the file.", calls),
            read_result,
            edit_result,
        ] {
            assert!(view.message(message, None).is_empty());
        }

        let closing = wire(&view.event(&EventKind::TextDelta {
            delta: "Done.".into(),
        }));
        assert_eq!(text(&closing[0].1), "Done.");
        assert!(view.message(Message::assistant("Done."), None).is_empty());
        // The next message does not continue the sentence.
        let next = wire(&view.event(&EventKind::TextDelta {
            delta: "More.".into(),
        }));
        assert_eq!(text(&next[0].1), "\n\nMore.");
    }

    #[test]
    fn quiet_heartbeat_responses_are_retained_without_live_or_replayed_text() {
        let mut view = View::default();
        let mut quiet = Message::assistant("Checked the session; nothing needs reporting.");
        quiet.control = Some(ControlKind::HeartbeatQuiet);
        assert!(view.message(quiet.clone(), None).is_empty());
        assert!(view
            .event(&EventKind::CompletionAccepted {
                summary: quiet.content.clone(),
            })
            .is_empty());
        assert!(view
            .event(&EventKind::FinalCreated {
                final_answer: quiet.content.clone(),
            })
            .is_empty());
        assert!(view.run_ended().is_empty());
        assert!(view.replay().is_empty());
        assert_eq!(view.rollout, [quiet]);

        // A later reply is still shown, with the hidden record kept in history.
        let visible = Message::assistant("The training has finished.");
        assert!(view.message(visible.clone(), None).is_empty());
        let live = wire(&view.run_ended());
        assert_eq!(live.len(), 1);
        assert_eq!(text(&live[0].1), visible.content);

        let saved = serde_json::to_vec(&view.rollout).unwrap();
        let restored = View::new(serde_json::from_slice(&saved).unwrap());
        assert_eq!(restored.rollout, view.rollout);
        let replayed: Vec<Value> = restored
            .replay()
            .iter()
            .map(|update| serde_json::to_value(update).unwrap())
            .collect();
        assert_eq!(replayed.len(), 1);
        assert_eq!(text(&replayed[0]), visible.content);
        assert_eq!(replayed[0]["_meta"]["mindcode"]["messageIndex"], 1);
    }

    #[test]
    fn an_action_that_never_ran_is_marked_as_skipped() {
        let read = action("c1", "read", json!({"path": "a.rs"}));
        let observation = Observation::deferred(read, "task_steering");
        let evidence = Evidence::from_observation("run", "batch", &observation);
        let unrun = observation.tool_message(&evidence);
        let mut view = View::default();
        let live = wire(&view.event(&EventKind::ObservationCreated {
            batch_id: "batch".into(),
            observation,
            evidence,
        }));
        // ACP has no status for it; the mark is for clients that look for it.
        assert_eq!(live[0].1["status"], "failed");
        assert_eq!(live[0].1["_meta"]["mindcode"]["skipped"], true);
        assert_eq!(live[0].1["rawOutput"]["status"], "deferred");

        let denied = AgentError::new(ErrorCode::ActionRejected, "not allowed");
        let edit = action("c2", "edit", json!({"path": "a.rs"}));
        let (failed, failure) = observed(edit, ExecOutcome::fail(denied));
        let failed = wire(&view.event(&failed));
        assert_eq!(failed[0].1["status"], "failed");
        assert!(failed[0].1["_meta"]["mindcode"]["skipped"].is_null());

        let call = |id: &str, name: &str| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: json!({"path": "a.rs"}),
        };
        let stored = View::new(vec![
            Message::assistant_tool_calls("", vec![call("c1", "read"), call("c2", "edit")]),
            unrun,
            failure,
        ]);
        let replayed: Vec<Value> = stored
            .replay()
            .iter()
            .map(|update| serde_json::to_value(update).unwrap())
            .collect();
        assert_eq!(replayed[0]["status"], "failed");
        assert_eq!(replayed[0]["_meta"]["mindcode"]["skipped"], true);
        assert_eq!(replayed[1]["status"], "failed");
        assert!(replayed[1]["_meta"]["mindcode"]["skipped"].is_null());
    }

    #[test]
    fn unstreamed_text_goes_to_whoever_is_not_asked_directly() {
        let mut view = View::new(Vec::new());
        view.event(&EventKind::TextDelta {
            delta: "Two options.".into(),
        });
        assert!(view
            .message(Message::assistant("Two options.\n\nWhich one?"), None)
            .is_empty());
        assert!(view
            .event(&EventKind::StateChanged {
                from: AgentState::Thinking,
                to: AgentState::WaitingForUser,
            })
            .is_empty());
        let asked = wire(&view.event(&EventKind::UserInputRequested {
            prompt_id: "p1".into(),
            question: "Which one?".into(),
            options: Vec::new(),
        }));
        assert_eq!(asked[0].0, Audience::Unasked);
        assert_eq!(text(&asked[0].1), "\n\nWhich one?");

        // Anything else that follows shows the text to everyone.
        assert!(view
            .message(Message::assistant("Final answer"), None)
            .is_empty());
        let ended = wire(&view.run_ended());
        assert_eq!(ended[0].0, Audience::All);
        assert_eq!(text(&ended[0].1), "\n\nFinal answer");
        assert!(view.run_ended().is_empty());
    }

    #[test]
    fn delayed_command_events_cannot_overwrite_a_finished_process() {
        let action = action(
            "c1",
            "command",
            json!({"command": "build", "mode": "session"}),
        );
        let mut view = View::default();
        let mut update = ProcessUpdate {
            source: mindcode_tools::ProcessSource {
                context: mindcode_core::ActionContext::default(),
                action: action.clone(),
            },
            result: json!({"state":"exited", "exit_code":0, "output":"done", "cursor_end":4}),
            finished: true,
            detached: true,
        };
        view.process(&update);
        let running = json!({"state":"running", "output":"", "cursor_end":0});
        let (observation, _) = observed(action, ExecOutcome::ok(running.clone()));
        let out = wire(&view.event(&observation));
        assert_eq!(out[0].1["status"], "completed");
        assert_eq!(out[0].1["rawOutput"]["output"], "done");
        update.result = running;
        update.finished = false;
        assert!(view.process(&update).is_empty());
    }

    #[test]
    fn notices_replay_in_position_without_merging() {
        let mut view = View::new(vec![Message::user("first"), Message::user("second")]);
        view.set_notices(vec![
            ConversationNotice {
                after: 1,
                text: "failure one".into(),
            },
            ConversationNotice {
                after: 1,
                text: "failure two".into(),
            },
        ]);
        let updates: Vec<Value> = view
            .replay()
            .iter()
            .map(|u| serde_json::to_value(u).unwrap())
            .collect();
        let texts: Vec<_> = updates.iter().map(text).collect();
        assert_eq!(texts, ["first", "failure one", "failure two", "second"]);
        assert_eq!(
            updates[1]["_meta"]["mindcode"]["kind"],
            "completion_feedback"
        );
        assert_ne!(
            updates[1]["_meta"]["mindcode"]["messageIndex"],
            updates[2]["_meta"]["mindcode"]["messageIndex"]
        );
        assert_eq!(view.replay().len(), 4);
    }

    #[test]
    fn a_stored_conversation_replays_in_order() {
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "command".into(),
            arguments: json!({"command": "ls"}),
        };
        let listed = json!({"ok": true, "result": {"stdout": "a.rs\n", "exit_code": 0}});
        let failed = json!({"ok": false, "result": null,
            "error": {"code": "TOOL_FAILED", "message": "no such directory"}});
        let view = View::new(vec![
            Message::user("list the files"),
            Message::control(ControlKind::Summary, "[conversation summary]"),
            Message::assistant_tool_calls("Looking.", vec![call("c1"), call("c2")]),
            Message::tool("c1", listed.to_string()),
            Message::tool("c2", failed.to_string()),
            Message::assistant("One file."),
        ]);
        let updates: Vec<Value> = view
            .replay()
            .iter()
            .map(|update| serde_json::to_value(update).unwrap())
            .collect();
        let kinds: Vec<&str> = updates
            .iter()
            .map(|update| update["sessionUpdate"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "user_message_chunk",
                "agent_message_chunk",
                "tool_call",
                "tool_call",
                "agent_message_chunk"
            ]
        );
        assert_eq!(updates[0]["_meta"]["mindcode"]["messageIndex"], 0);
        assert_eq!(updates[1]["_meta"]["mindcode"]["messageIndex"], 2);
        assert_eq!(
            (&updates[2]["status"], &updates[2]["rawOutput"]["stdout"]),
            (&json!("completed"), &json!("a.rs\n"))
        );
        assert_eq!(
            (&updates[3]["status"], &updates[3]["rawOutput"]["message"]),
            (&json!("failed"), &json!("no such directory"))
        );
        assert_eq!(updates[4]["_meta"]["mindcode"]["messageIndex"], 5);
    }
}
