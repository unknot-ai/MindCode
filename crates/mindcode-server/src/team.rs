//! One level of delegation. The session's agent hands parts of its task to
//! child agents. Each child has a session of its own, kept in memory for as
//! long as the task that created it. Agents talk through inboxes that are
//! read right before a model call, and draw on one allowance of steps and
//! tool calls.

use async_trait::async_trait;
use mindcode_core::{
    format_question, ActionContext, CompletionClaim, CompletionGate, EventKind, ExecOutcome,
    GateContext, PreparedAction, Risk, TaskBudgetLimits, TaskSnapshot, TaskStatus, ToolSpec,
};
use mindcode_log::SessionLog;
use mindcode_runtime::{DefaultCompletionGate, Inbox, InboxError, SharedBudget};
use mindcode_session::{
    Conversation, Engine, Session, SessionConfig, SessionError, SessionEvent, TaskRequest,
};
use mindcode_tools::{failure, Plan, Tool};
use mindcode_trace::TraceWriter;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

/// The agent of the session itself.
pub(crate) const ROOT: &str = "main";
const MAX_CHILDREN: usize = 5;
const MAX_TEXT_CHARS: usize = 8000;
const INBOX_MESSAGES: usize = 64;
const INBOX_BODY_BYTES: usize = 64 * 1024;
/// How long `wait_agent` waits for news.
const WAIT: Duration = Duration::from_secs(300);
/// How long `interrupt_agent` waits for the task to end.
const SETTLE: Duration = Duration::from_secs(5);

/// Puts a child agent together: its name and the inbox it reads.
pub(crate) type Hire = Arc<dyn Fn(&str, Arc<Inbox>) -> Result<Engine, String> + Send + Sync>;

/// A stable code and an explanation for the model.
type Refusal = (&'static str, String);

struct Child {
    name: String,
    session: Session,
    inbox: Arc<Inbox>,
    /// What the root has been told. A task that is not running any more has
    /// left a note in the root's inbox.
    status: TaskStatus,
    reason: String,
    /// The answer, question or failure the task stopped with.
    report: Option<String>,
}

#[derive(Default)]
struct State {
    children: BTreeMap<String, Child>,
    closed: bool,
    closing: Vec<tokio::task::JoinHandle<()>>,
    watching: Vec<tokio::task::JoinHandle<()>>,
    /// Never reused, so that a late event of a dismissed child finds nobody.
    hired: u32,
    /// How often waiting agents were told to look up.
    nudges: u64,
}

pub(crate) struct Team {
    session_id: String,
    workspace: std::path::PathBuf,
    /// The budget of each child task, and of all agents together.
    limits: TaskBudgetLimits,
    root: Arc<Inbox>,
    budget: Arc<SharedBudget>,
    state: Mutex<State>,
    changed: Notify,
    log: SessionLog,
    trace: TraceWriter,
}

fn inbox() -> Arc<Inbox> {
    Arc::new(Inbox::new(INBOX_MESSAGES, INBOX_BODY_BYTES))
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => format!("{}\n[truncated]", &text[..end]),
        None => text.to_string(),
    }
}

fn gone(error: SessionError) -> Refusal {
    ("agent_unavailable", error.to_string())
}

impl Team {
    pub fn new(
        session_id: &str,
        workspace: std::path::PathBuf,
        limits: TaskBudgetLimits,
        log: SessionLog,
        trace: TraceWriter,
    ) -> Self {
        Self {
            session_id: session_id.to_string(),
            workspace,
            limits,
            root: inbox(),
            budget: Arc::new(SharedBudget::new(
                limits.max_steps,
                limits.max_tool_calls,
                None,
            )),
            state: Mutex::default(),
            changed: Notify::new(),
            log,
            trace,
        }
    }

    pub fn root_inbox(&self) -> Arc<Inbox> {
        self.root.clone()
    }

    pub fn budget(&self) -> Arc<SharedBudget> {
        self.budget.clone()
    }

    /// Grants the joint allowance anew: the user started or resumed a task.
    pub fn renew(&self) {
        self.budget
            .reset(self.limits.max_steps, self.limits.max_tool_calls, None);
    }

    /// Ends a wait early: its agent has something else to attend to.
    pub fn nudge(&self) {
        self.state.lock().unwrap().nudges += 1;
        self.changed.notify_waiters();
    }

    /// Dismisses the children: the task they worked for is over.
    pub fn disband(&self) {
        let mut state = self.state.lock().unwrap();
        let children = std::mem::take(&mut state.children);
        state.closing.retain(|task| !task.is_finished());
        for child in children.into_values() {
            child.inbox.close();
            state.closing.push(tokio::spawn(async move {
                child.session.close().await;
            }));
        }
        drop(state);
        self.root.drain();
        self.changed.notify_waiters();
    }

    /// Prevents new children and waits for their sessions and trace writers.
    pub async fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.disband();
        let closing = std::mem::take(&mut self.state.lock().unwrap().closing);
        for task in closing {
            let _ = task.await;
        }
        let watching = std::mem::take(&mut self.state.lock().unwrap().watching);
        for task in watching {
            let _ = task.await;
        }
    }

    /// Why the root's task cannot be complete yet.
    fn unsettled(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        let mut reasons: Vec<String> = state
            .children
            .iter()
            .filter(|(_, child)| !child.status.is_terminal())
            .map(|(id, child)| {
                format!(
                    "agent {id} has not finished its task ({:?}): wait for it with wait_agent, \
                     answer or continue it with followup_task, or cancel it with interrupt_agent",
                    child.status
                )
            })
            .collect();
        // Notes of finished children are queued under the same lock.
        if self.root.pending_count() > 0 {
            reasons.push("messages from other agents arrived and must be read first".into());
        }
        reasons
    }

    fn rows(&self) -> Vec<Value> {
        let state = self.state.lock().unwrap();
        let children = state.children.iter().map(|(id, child)| {
            json!({
                "agent_id": id,
                "name": child.name,
                "status": child.status,
                "reason": child.reason,
                "report": child.report,
                "unread_messages": child.inbox.pending_count(),
            })
        });
        children.collect()
    }

    pub fn child(&self, id: &str) -> Result<Session, Refusal> {
        let state = self.state.lock().unwrap();
        match state.children.get(id) {
            Some(child) => Ok(child.session.clone()),
            None => Err(("unknown_agent", format!("there is no child agent {id}"))),
        }
    }

    fn task(&self, text: &str) -> TaskRequest {
        TaskRequest {
            text: format!("Task delegated by the main agent:\n{text}"),
            criteria: Vec::new(),
            budget: self.limits,
        }
    }

    async fn spawn(
        self: &Arc<Self>,
        hire: &Hire,
        name: &str,
        task: &str,
    ) -> Result<Value, Refusal> {
        let (id, session) = {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return Err(("agent_unavailable", "the session is stopping".into()));
            }
            if state.children.len() >= MAX_CHILDREN {
                let message = format!(
                    "a task has at most {MAX_CHILDREN} child agents; give one that has \
                     finished more work with followup_task"
                );
                return Err(("too_many_agents", message));
            }
            let id = format!("a{}", state.hired + 1);
            let inbox = inbox();
            let engine = hire(&id, inbox.clone()).map_err(|cause| ("agent_unavailable", cause))?;
            let session = Session::spawn(
                Conversation::new(format!("{}-{id}", self.session_id), &self.workspace),
                engine,
                SessionConfig {
                    agent_id: id.clone(),
                    store: None,
                },
            );
            state.hired += 1;
            let child = Child {
                name: name.to_string(),
                session: session.clone(),
                inbox,
                status: TaskStatus::Running,
                reason: "STARTED".into(),
                report: None,
            };
            state.children.insert(id.clone(), child);
            (id, session)
        };
        let started = match session.attach().await {
            Ok((_, events)) => {
                {
                    let mut state = self.state.lock().unwrap();
                    state.watching.retain(|task| !task.is_finished());
                    state
                        .watching
                        .push(tokio::spawn(self.clone().watch(id.clone(), events)));
                }
                session.submit(self.task(task)).await.map(drop)
            }
            Err(error) => Err(error),
        };
        if let Err(error) = started {
            self.state.lock().unwrap().children.remove(&id);
            session.close().await;
            return Err(gone(error));
        }
        Ok(json!({"agent_id": id, "name": name, "status": TaskStatus::Running}))
    }

    /// Follows a child: its Runs are traced, and the root hears when its
    /// task stops.
    async fn watch(self: Arc<Self>, id: String, mut events: mpsc::UnboundedReceiver<SessionEvent>) {
        let mut report = None;
        while let Some(event) = events.recv().await {
            match event {
                SessionEvent::Run(event) => {
                    let _ = self.trace.append(&event);
                    let _ = self.log.run_event(&event);
                    if let EventKind::UserInputRequested {
                        question, options, ..
                    } = event.kind
                    {
                        report = Some(format_question(&question, &options));
                    }
                }
                SessionEvent::RunEnded {
                    final_answer,
                    error,
                    ..
                } => report = final_answer.or(error.map(|error| error.message)),
                SessionEvent::Task(task) => self.heard(&id, &task, report.take()),
                _ => {}
            }
        }
    }

    fn heard(&self, id: &str, task: &TaskSnapshot, report: Option<String>) {
        let _ = self.log.record(
            "agent_task",
            json!({"agent": id, "task_id": task.task_id, "status": task.status, "reason": task.reason}),
        );
        let mut state = self.state.lock().unwrap();
        let Some(child) = state.children.get_mut(id) else {
            return;
        };
        child.status = task.status;
        child.reason = task.reason.clone();
        let kind = match task.status {
            TaskStatus::Running => None,
            TaskStatus::WaitingInput => Some("question"),
            TaskStatus::PausedDecision => Some("task_paused"),
            TaskStatus::Completed => Some("task_completed"),
            TaskStatus::FailedRuntime => Some("task_failed"),
            TaskStatus::Cancelled | TaskStatus::Abandoned => Some("task_cancelled"),
        };
        if let Some(kind) = kind {
            child.report = report.as_deref().map(clip);
            let body = child.report.as_deref().unwrap_or(&task.reason);
            // A full inbox loses the note, not the report: `list_agents` has it.
            let _ = self.root.enqueue(id, kind, body);
        }
        drop(state);
        self.changed.notify_waiters();
    }

    fn send(&self, from: &str, target: &str, text: &str) -> Result<Value, Refusal> {
        if from == target {
            return Err(("invalid_target", "an agent cannot write to itself".into()));
        }
        let (inbox, idle) = if target == ROOT {
            (self.root.clone(), false)
        } else {
            let state = self.state.lock().unwrap();
            match state.children.get(target) {
                Some(child) => (child.inbox.clone(), child.status != TaskStatus::Running),
                None => return Err(("unknown_agent", format!("there is no agent {target}"))),
            }
        };
        let message_id = inbox
            .enqueue(from, "message", text)
            .map_err(|error| match error {
                InboxError::Full => (
                    "inbox_full",
                    format!("{target} has too many unread messages"),
                ),
                InboxError::Closed => ("agent_unavailable", format!("{target} has been dismissed")),
                InboxError::BodyTooLarge => ("too_large", "the message is too long".to_string()),
            })?;
        let mut sent = json!({"message_id": message_id, "to": target});
        if idle {
            sent["note"] = json!(
                "the agent is not working; it reads the message once followup_task gives it work"
            );
        }
        Ok(sent)
    }

    /// An instruction reaches a child the way a prompt reaches the session:
    /// it starts a task, resumes a paused one, answers a question or steers
    /// the running task.
    async fn followup(&self, target: &str, text: &str) -> Result<Value, Refusal> {
        let session = self.child(target)?;
        let snapshot = session.snapshot().await.map_err(gone)?;
        let unfinished = snapshot.task.filter(|task| !task.status.is_terminal());
        let (done, outcome) = match unfinished.map(|task| task.status) {
            None => ("started", session.submit(self.task(text)).await.map(drop)),
            Some(TaskStatus::PausedDecision) => (
                "resumed",
                session.resume(Some(text.to_string()), None).await.map(drop),
            ),
            Some(TaskStatus::WaitingInput) => match snapshot.question {
                Some(question) => ("answered", session.answer(question.prompt_id, text).await),
                None => (
                    "answered",
                    Err(SessionError::Rejected("the task is busy".into())),
                ),
            },
            Some(_) => match snapshot.run {
                Some(run) => (
                    "steered",
                    session.steer(run.task_id, run.run_number, text).await,
                ),
                None => (
                    "steered",
                    Err(SessionError::Rejected("the task is between runs".into())),
                ),
            },
        };
        outcome.map_err(|error| {
            (
                "not_accepted",
                format!("{error}; try again in a later step"),
            )
        })?;
        if let Some(child) = self.state.lock().unwrap().children.get_mut(target) {
            // The child works again before its events say so.
            child.status = TaskStatus::Running;
        }
        self.nudge();
        Ok(json!({"agent_id": target, "instruction": done, "status": TaskStatus::Running}))
    }

    async fn interrupt(&self, target: &str) -> Result<Value, Refusal> {
        let session = self.child(target)?;
        let snapshot = session.snapshot().await.map_err(gone)?;
        let status = match snapshot.task {
            Some(task) if !task.status.is_terminal() => {
                session.cancel().await.map_err(gone)?;
                // A Run in flight has to stop first.
                match self.ended(target).await {
                    Some(status) => json!(status),
                    None => json!("CANCELLING"),
                }
            }
            Some(task) => json!(task.status),
            None => Value::Null,
        };
        Ok(json!({"agent_id": target, "status": status}))
    }

    /// Waits a moment until the root has heard that a child's task ended.
    async fn ended(&self, id: &str) -> Option<TaskStatus> {
        let timeout = tokio::time::sleep(SETTLE);
        tokio::pin!(timeout);
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let status = self.state.lock().unwrap().children.get(id)?.status;
            if status.is_terminal() {
                return Some(status);
            }
            tokio::select! {
                _ = &mut changed => {}
                _ = &mut timeout => return None,
            }
        }
    }

    /// Returns once the agent has unread messages, nobody is left to wait
    /// for, the agent was nudged, or the wait has lasted long enough. The
    /// flag says whether there was anything to wait for.
    async fn wait(&self, agent: &str, patience: Duration) -> Result<(Value, bool), Refusal> {
        let (inbox, nudges) = {
            let state = self.state.lock().unwrap();
            let inbox = match state.children.get(agent) {
                Some(child) => child.inbox.clone(),
                None if agent == ROOT => self.root.clone(),
                None => return Err(("agent_unavailable", "this agent has been dismissed".into())),
            };
            (inbox, state.nudges)
        };
        let timeout = tokio::time::sleep(patience);
        tokio::pin!(timeout);
        let (waited, timed_out) = loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.state.lock().unwrap();
                if inbox.pending_count() > 0 || state.nudges != nudges {
                    break (true, false);
                }
                // A child waits for the root, which is there as long as it is.
                let working = |child: &Child| child.status == TaskStatus::Running;
                if agent == ROOT && !state.children.values().any(working) {
                    break (false, false);
                }
            }
            tokio::select! {
                _ = &mut changed => {}
                _ = inbox.wait_for_message() => {}
                _ = &mut timeout => break (true, true),
            }
        };
        let result = json!({
            "timed_out": timed_out,
            "unread_messages": inbox.pending_count(),
            "agents": self.rows(),
        });
        Ok((result, waited))
    }
}

/// The root's task is complete only when every child's task has ended and
/// the root has read what they reported.
pub(crate) struct Settled(pub Arc<Team>);

#[async_trait]
impl CompletionGate for Settled {
    async fn validate(
        &self,
        ctx: GateContext<'_>,
        claim: &CompletionClaim,
    ) -> Result<(), Vec<String>> {
        DefaultCompletionGate.validate(ctx, claim).await?;
        let reasons = self.0.unsettled();
        if reasons.is_empty() {
            Ok(())
        } else {
            Err(reasons)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Spawn,
    Send,
    Followup,
    Wait,
    Interrupt,
    List,
}

struct TeamTool {
    team: Arc<Team>,
    op: Op,
    /// Only the root hires.
    hire: Option<Hire>,
}

/// What the session's agent works with its children through.
pub(crate) fn root_tools(team: &Arc<Team>, hire: Hire) -> Vec<Arc<dyn Tool>> {
    let ops = [
        Op::Spawn,
        Op::Send,
        Op::Followup,
        Op::Wait,
        Op::Interrupt,
        Op::List,
    ];
    let tool = |op| -> Arc<dyn Tool> {
        Arc::new(TeamTool {
            team: team.clone(),
            op,
            hire: Some(hire.clone()),
        })
    };
    ops.into_iter().map(tool).collect()
}

/// A child talks and waits; it neither hires nor directs.
pub(crate) fn child_tools(team: &Arc<Team>) -> Vec<Arc<dyn Tool>> {
    let tool = |op| -> Arc<dyn Tool> {
        Arc::new(TeamTool {
            team: team.clone(),
            op,
            hire: None,
        })
    };
    [Op::Send, Op::Wait, Op::List]
        .into_iter()
        .map(tool)
        .collect()
}

fn text(arguments: &Value, field: &str) -> Result<String, String> {
    let value = arguments[field].as_str().unwrap_or_default();
    if value.trim().is_empty() || value.chars().count() > MAX_TEXT_CHARS {
        return Err(format!(
            "{field} must be non-empty text of at most {MAX_TEXT_CHARS} characters"
        ));
    }
    Ok(value.to_string())
}

#[async_trait]
impl Tool for TeamTool {
    fn spec(&self) -> ToolSpec {
        let target = json!({"type": "string", "description": "An agent ID, e.g. a1."});
        let (name, description, properties, required) = match self.op {
            Op::Spawn => (
                "spawn_agent",
                "Start a child agent on a bounded part of the task that can proceed on its own, \
                 with files no other agent is changing. Do simple work yourself. The child \
                 starts with no history, so the task must say everything it needs. Returns at \
                 once with the agent's ID; its report arrives as a message before one of your \
                 next steps. A task has at most 5 child agents.",
                json!({
                    "task": {"type": "string", "description": "What the child has to do and report."},
                    "name": {"type": "string", "description": "A short label for the child."},
                }),
                vec!["task"],
            ),
            Op::Send => (
                "send_message",
                "Leave a message for another agent of this task; `main` is the agent that \
                 delegates. The recipient reads it before its next step. A message neither \
                 starts nor resumes an agent that is not working.",
                json!({"target": target, "message": {"type": "string"}}),
                vec!["target", "message"],
            ),
            Op::Followup => (
                "followup_task",
                "Give a child agent an instruction. A working child takes it up at its next \
                 step, a child that asked a question receives it as the answer, a paused child \
                 resumes with it, and a child that has finished starts a new task with its \
                 history kept.",
                json!({"target": target, "instruction": {"type": "string"}}),
                vec!["target", "instruction"],
            ),
            Op::Wait => (
                "wait_agent",
                "Wait until a message arrives for you or no other agent is working, for a few \
                 minutes at most. Messages are shown to you by themselves before your next \
                 step; waiting neither stops agents nor needs repeating to stay informed.",
                json!({}),
                vec![],
            ),
            Op::Interrupt => (
                "interrupt_agent",
                "Cancel the task a child agent is working on. The agent and its history stay \
                 for a later followup_task; what it already did is not undone.",
                json!({"target": target}),
                vec!["target"],
            ),
            Op::List => (
                "list_agents",
                "List the child agents of this task: ID, state of their task, and the report, \
                 question or failure it stopped with.",
                json!({}),
                vec![],
            ),
        };
        ToolSpec {
            name: name.into(),
            description: description.into(),
            parameters: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            }),
        }
    }

    // Nothing here touches the workspace; what a child does is authorized
    // call by call.
    fn plan(&self, _: &ActionContext, arguments: &Value) -> Result<Plan, String> {
        match self.op {
            Op::Spawn => {
                text(arguments, "task")?;
                if arguments.get("name").is_some() {
                    text(arguments, "name")?;
                }
            }
            Op::Send => drop(text(arguments, "message")?),
            Op::Followup => drop(text(arguments, "instruction")?),
            Op::Wait | Op::Interrupt | Op::List => {}
        }
        Ok(Plan {
            timeout: if self.op == Op::Wait {
                mindcode_core::ActionTimeout::After(WAIT + Duration::from_secs(30))
            } else {
                mindcode_core::ActionTimeout::Default
            },
            // One at a time, in the order the model gave.
            concurrency_key: Some("team".into()),
            ..Plan::new(Risk::ReadOnly)
        })
    }

    async fn call(&self, ctx: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let arguments = &prepared.action.arguments;
        let field = |name: &str| arguments[name].as_str().unwrap_or_default();
        let team = &self.team;
        let done = match (self.op, &self.hire) {
            (Op::Spawn, Some(hire)) => {
                let name = arguments["name"].as_str().unwrap_or("agent");
                team.spawn(hire, name, field("task")).await
            }
            (Op::Spawn, None) => Err(("not_allowed", "only the main agent delegates".into())),
            (Op::Send, _) => team.send(&ctx.agent_id, field("target"), field("message")),
            (Op::Followup, _) => team.followup(field("target"), field("instruction")).await,
            (Op::Interrupt, _) => team.interrupt(field("target")).await,
            (Op::List, _) => Ok(json!({"you": ctx.agent_id, "agents": team.rows()})),
            (Op::Wait, _) => match team.wait(&ctx.agent_id, WAIT).await {
                // What a wait brings arrives as messages, so waiting again
                // is no sign of a loop, unless there was nothing to wait for.
                Ok((result, waited)) => {
                    return ExecOutcome {
                        silent_wait: waited,
                        ..ExecOutcome::ok(result)
                    }
                }
                Err(refusal) => Err(refusal),
            },
        };
        match done {
            Ok(result) => ExecOutcome::ok(result),
            Err((reason, message)) => failure(reason, message),
        }
    }
}
