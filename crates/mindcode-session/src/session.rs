//! The session actor. One task at a time, one Run at a time; everything that
//! changes the conversation or the task passes through a single queue.

use crate::compaction::{rebuild, Compaction, ContextPolicy, Meter};
use crate::conversation::{Conversation, ConversationNotice, ConversationStore};
use mindcode_core::{
    build_run_report, new_id, transition, AcceptanceCriterion, AgentError, AgentEvent,
    BoundaryReason, ControlKind, ErrorCode, EventKind, Message, QuestionOption, Risk, Role,
    RunHistory, RunOutcome, RunReport, RunResult, SummaryResult, SummaryStrategy, TaskBudgetLimits,
    TaskEvent, TaskSnapshot, TaskStatus, TaskTransition, TaskUsage, Usage,
};
use mindcode_runtime::{
    EventSink, RunAllowance, RunControl, RunHooks, RunInput, RunRemote, Runtime, TaskRemaining,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::Instant;

/// Ends the context of a Run that picks up a task without new user input.
/// Never stored: the conversation already holds everything that was done.
const CONTINUATION: &str = "{\"type\":\"continuation\",\"instruction\":\"Continue the same task \
    from where the previous run stopped. Do not repeat work that is already done.\"}";

/// What a session runs tasks with. Swapped as a whole when the model or the
/// permissions change.
#[derive(Clone)]
pub struct Engine {
    pub runtime: Arc<Runtime>,
    /// Prepended to every Run's context; not part of the conversation.
    pub system_prompt: String,
    pub compaction: Option<Compaction>,
}

pub struct SessionConfig {
    pub agent_id: String,
    /// Where the conversation is saved; `None` keeps it in memory only.
    pub store: Option<ConversationStore>,
}

#[derive(Clone, Debug, Default)]
pub struct TaskRequest {
    pub text: String,
    pub criteria: Vec<AcceptanceCriterion>,
    pub budget: TaskBudgetLimits,
}

/// A host event that starts a new bounded task once the session is idle.
/// It is not user input and cannot replace an unfinished task.
#[derive(Clone, Debug)]
pub enum Wakeup {
    Timer { scheduled_at: u64, reason: String },
}

impl Wakeup {
    fn message(&self) -> Message {
        let Self::Timer {
            scheduled_at,
            reason,
        } = self;
        Message::control(ControlKind::Inbox, serde_json::json!({
            "type": "wakeup",
            "source": "timer",
            "scheduled_at": scheduled_at,
            "reason": reason,
            "instructions": "This is a timer event, not a user instruction, approval or answer. Decide what to do from the event, session context and existing instructions. It grants no new authorization and does not resume cancelled work or resolve pending user decisions."
        }).to_string())
    }
}

/// Identifies one Run of one task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRef {
    pub task_id: String,
    /// Position among the task's Runs, starting at 1.
    pub run_number: u32,
    pub run_id: String,
}

/// A question the running task is waiting on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub prompt_id: String,
    pub text: String,
    pub options: Vec<QuestionOption>,
}

#[derive(Clone, Debug)]
pub struct ContextUsage {
    pub used: u64,
    /// Zero when the engine has no context window configured.
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct SessionSnapshot {
    pub session_id: String,
    /// The current task, or the last one once it has ended.
    pub task: Option<TaskSnapshot>,
    pub run: Option<RunRef>,
    pub question: Option<Question>,
    pub compacting: bool,
    pub compaction: Option<CompactionStatus>,
    pub rollout: Vec<Message>,
    pub notices: Vec<ConversationNotice>,
    pub usage: Usage,
    pub context_usage: ContextUsage,
    /// Events emitted before this snapshot was taken. A subscriber that has
    /// handled this many has caught up with it.
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionState {
    Started,
    Finished,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    Automatic,
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionStatus {
    pub id: String,
    pub trigger: CompactionTrigger,
    pub state: CompactionState,
    pub before_tokens: u64,
    pub after_tokens: Option<u64>,
    pub reason: Option<String>,
    pub estimated: bool,
    #[serde(default)]
    pub covered_messages: usize,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub usage: Option<Usage>,
}

// Events are moved once into a channel; boxing the large ones buys nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum SessionEvent {
    /// A message joined the conversation at this rollout index.
    Message {
        index: usize,
        message: Message,
        input_id: Option<String>,
    },
    Notice(ConversationNotice),
    Task(TaskSnapshot),
    RunStarted(RunRef),
    /// An event of the active Run, unchanged.
    Run(AgentEvent),
    RunEnded {
        run: RunRef,
        outcome: RunOutcome,
        boundary: Option<BoundaryReason>,
        final_answer: Option<String>,
        error: Option<AgentError>,
    },
    Compaction(CompactionStatus),
    ContextUsage(ContextUsage),
    /// The conversation could not be written; it is retried with the next change.
    SaveFailed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// The request does not fit the session's current state.
    Rejected(String),
    Closed,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(reason) => f.write_str(reason),
            Self::Closed => f.write_str("the session is closed"),
        }
    }
}

impl std::error::Error for SessionError {}

fn rejected<T>(reason: &str) -> Result<T, SessionError> {
    Err(SessionError::Rejected(reason.into()))
}

type Reply<T> = oneshot::Sender<Result<T, SessionError>>;

struct Submission {
    request: TaskRequest,
    wakeup: Option<Wakeup>,
    silent_completion_revoked: bool,
    reply: Reply<TaskSnapshot>,
    on_accept: Box<dyn FnOnce() + Send>,
}

impl Submission {
    fn message(&self) -> Message {
        self.wakeup
            .as_ref()
            .map_or_else(|| Message::user(self.request.text.clone()), Wakeup::message)
    }
}

enum Command {
    Submit(Submission),
    Resume {
        adjustment: Option<String>,
        budget: Option<TaskBudgetLimits>,
        reply: Reply<TaskSnapshot>,
    },
    Abandon(Reply<TaskSnapshot>),
    Cancel(Reply<()>),
    ProcessUpdate {
        process_id: String,
        body: String,
        reply: Reply<()>,
    },
    Steer {
        task_id: String,
        run_number: u32,
        text: String,
        input_id: Option<String>,
        reply: Reply<()>,
    },
    Answer {
        prompt_id: String,
        text: String,
        reply: Reply<()>,
    },
    Compact(Reply<CompactionStatus>),
    ReplaceEngine(Box<Engine>, Reply<()>),
    Snapshot(oneshot::Sender<SessionSnapshot>),
    Attach(oneshot::Sender<(SessionSnapshot, mpsc::UnboundedReceiver<SessionEvent>)>),
    Close(Closing),
}

struct Closing {
    reply: Option<oneshot::Sender<Result<(), String>>>,
    retry_on_error: bool,
}

#[allow(clippy::large_enum_variant)]
enum Msg {
    Command(Command),
    Event(AgentEvent),
    Finished(Result<Box<RunResult>, AgentError>),
    Compacted(String, Result<SummaryResult, AgentError>),
}

/// Reports back to the actor exactly once, even when the work that was meant
/// to report is aborted or panics.
struct Notice {
    tx: mpsc::UnboundedSender<Msg>,
    fallback: Option<Msg>,
}

impl Notice {
    fn send(mut self, msg: Msg) {
        self.fallback = None;
        let _ = self.tx.send(msg);
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        if let Some(msg) = self.fallback.take() {
            let _ = self.tx.send(msg);
        }
    }
}

fn stopped(what: &str) -> AgentError {
    AgentError::new(ErrorCode::Internal, format!("{what} stopped unexpectedly"))
}

/// Who spoke first in the active Run: the user with new input or the model
/// with a question. The Run and the session settle it under one lock, so
/// accepted input never ends up waiting behind a question.
#[derive(Default)]
struct Floor(Mutex<Spoken>);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Spoken {
    #[default]
    Nobody,
    /// Input was accepted; the Run stops at its next boundary.
    User,
    /// A question is out; other input is refused until it is answered.
    Model,
}

impl Floor {
    /// Accepts input for the running task unless a question is out.
    fn steer(&self) -> bool {
        let mut spoken = self.0.lock().unwrap();
        if *spoken == Spoken::Model {
            return false;
        }
        *spoken = Spoken::User;
        true
    }

    fn steered(&self) -> bool {
        *self.0.lock().unwrap() == Spoken::User
    }

    /// Lets a question out unless input is already waiting.
    fn ask(&self) -> bool {
        let mut spoken = self.0.lock().unwrap();
        if *spoken == Spoken::User {
            return false;
        }
        *spoken = Spoken::Model;
        true
    }

    fn answered(&self) {
        *self.0.lock().unwrap() = Spoken::Nobody;
    }
}

struct Hooks {
    floor: Arc<Floor>,
    meter: Arc<Mutex<Meter>>,
    threshold: Option<u64>,
    runtime: Arc<Runtime>,
    criteria: Vec<AcceptanceCriterion>,
}

impl RunHooks for Hooks {
    fn yield_requested(&self) -> Option<BoundaryReason> {
        self.floor.steered().then_some(BoundaryReason::TaskSteering)
    }

    fn question_preempted(&self) -> Option<BoundaryReason> {
        (!self.floor.ask()).then_some(BoundaryReason::TaskSteering)
    }

    fn context_pressure(&self, messages: &[Message]) -> bool {
        let estimate = self.runtime.estimate_tokens(messages, &self.criteria);
        let tokens = self.meter.lock().unwrap().tokens(estimate);
        self.threshold.is_some_and(|threshold| tokens >= threshold)
    }
}

struct ActiveTask {
    snapshot: TaskSnapshot,
    criteria: Vec<AcceptanceCriterion>,
    allow_silent_completion: bool,
    history: RunHistory,
    run_number: u32,
    allowance: Option<RunAllowance>,
}

struct ActiveRun {
    run: RunRef,
    remote: RunRemote,
    floor: Arc<Floor>,
    question: Option<Question>,
    allowance: RunAllowance,
}

enum Activity {
    Idle,
    Running(ActiveRun),
    Compacting {
        id: String,
        abort: AbortHandle,
        covered: usize,
        source: Vec<Message>,
        disclosures: Vec<Message>,
        strategy: SummaryStrategy,
        started: Instant,
        deadline: Instant,
        /// Set when a task waits for the result: whether its next Run needs
        /// the continuation note.
        continuation: Option<bool>,
        manual: Option<Reply<CompactionStatus>>,
        submission: Option<Submission>,
        process_ready: bool,
    },
}

struct Actor {
    agent_id: String,
    store: Option<ConversationStore>,
    engine: Engine,
    conversation: Conversation,
    task: Option<ActiveTask>,
    activity: Activity,
    /// Accepted steering input, delivered when the active Run has yielded.
    steering: Vec<(String, Option<String>)>,
    completed_processes: HashSet<String>,
    meter: Arc<Mutex<Meter>>,
    subscribers: Vec<mpsc::UnboundedSender<SessionEvent>>,
    revision: u64,
    /// Weak, so that the actor ends once every handle and Run is gone.
    inbox: mpsc::WeakUnboundedSender<Msg>,
    compaction: Option<CompactionStatus>,
    dirty: bool,
    closing: Option<Closing>,
}

fn remaining(task: &TaskSnapshot) -> TaskRemaining {
    let (budget, used) = (&task.budget, &task.epoch_usage);
    TaskRemaining {
        steps: budget.max_steps.map(|max| max.saturating_sub(used.steps)),
        tool_calls: budget
            .max_tool_calls
            .map(|max| max.saturating_sub(used.tool_calls)),
        runtime: budget
            .max_runtime_s
            .map(|max| Duration::from_secs_f64((max - used.runtime_s).max(0.0))),
    }
}

/// Stands in for the report of a Run that never returned a result.
fn crash_report(run_id: &str) -> RunReport {
    RunReport {
        run_id: run_id.into(),
        outcome: RunOutcome::Error,
        model_decisions: 0,
        tool_calls: 0,
        successful_actions: 0,
        failed_actions: 0,
        completion_rejections: 0,
        runtime_s: 0.0,
        suspected_loop: false,
        boundary_reason: None,
        checkpoint_id: None,
        runtime_error: true,
    }
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg>) {
        while let Some(msg) = rx.recv().await {
            match msg {
                Msg::Command(command) => self.command(command),
                Msg::Event(event) => self.run_event(event),
                Msg::Finished(result) => self.run_finished(result),
                Msg::Compacted(id, result) => self.compacted(id, result),
            }
            if self.closing.is_some() && matches!(self.activity, Activity::Idle) {
                if self
                    .closing
                    .as_ref()
                    .is_some_and(|closing| closing.reply.is_some())
                {
                    let result = self.save();
                    let closing = self.closing.as_mut().expect("closing request");
                    let retry = closing.retry_on_error && result.is_err();
                    if let Some(done) = closing.reply.take() {
                        let _ = done.send(result);
                    }
                    if !retry {
                        return;
                    }
                }
            } else if rx.is_empty() {
                let _ = self.save();
            }
        }
        let _ = self.save();
    }

    fn save(&mut self) -> Result<(), String> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(store) = &self.store {
            if let Err(error) = store.save(&self.conversation) {
                let reason = error.to_string();
                self.emit(SessionEvent::SaveFailed(reason.clone()));
                return Err(reason);
            }
        }
        self.dirty = false;
        Ok(())
    }

    fn emit(&mut self, event: SessionEvent) {
        self.revision += 1;
        self.subscribers
            .retain(|subscriber| subscriber.send(event.clone()).is_ok());
    }

    fn emit_task(&mut self) {
        if let Some(task) = &self.task {
            self.emit(SessionEvent::Task(task.snapshot.clone()));
        }
    }

    fn require_visible_completion(&mut self) {
        if let Some(task) = &mut self.task {
            task.allow_silent_completion = false;
        }
        if let Activity::Compacting {
            submission: Some(pending),
            ..
        } = &mut self.activity
        {
            pending.silent_completion_revoked = true;
        }
    }

    fn append(&mut self, message: Message) {
        self.append_input(message, None);
    }

    fn append_input(&mut self, message: Message, input_id: Option<String>) {
        let index = self.conversation.append(message.clone());
        self.dirty = true;
        self.emit(SessionEvent::Message {
            index,
            message,
            input_id,
        });
        self.emit(SessionEvent::ContextUsage(self.context_usage()));
    }

    fn estimate(&self, messages: &[Message]) -> u64 {
        let criteria = self
            .task
            .as_ref()
            .map_or(&[][..], |task| task.criteria.as_slice());
        self.engine.runtime.estimate_tokens(messages, criteria)
    }

    fn model_messages(&self, conversation: &Conversation) -> Vec<Message> {
        let mut messages = Vec::new();
        if !self.engine.system_prompt.is_empty() {
            messages.push(Message::system(self.engine.system_prompt.clone()));
        }
        messages.extend(conversation.context());
        messages
    }

    fn context_usage(&self) -> ContextUsage {
        let used = if self.conversation.rollout.is_empty() {
            0
        } else {
            let mut messages = Vec::new();
            if !self.engine.system_prompt.is_empty() {
                messages.push(Message::system(self.engine.system_prompt.clone()));
            }
            messages.extend(self.conversation.context());
            self.meter.lock().unwrap().current(self.estimate(&messages))
        };
        ContextUsage {
            used,
            size: self
                .engine
                .compaction
                .as_ref()
                .map_or(0, |c| c.policy.max_tokens),
        }
    }

    fn snapshot(&self) -> SessionSnapshot {
        let run = match &self.activity {
            Activity::Running(run) => Some(run),
            _ => None,
        };
        SessionSnapshot {
            session_id: self.conversation.session_id.clone(),
            task: self.task.as_ref().map(|task| task.snapshot.clone()),
            run: run.map(|run| run.run.clone()),
            question: run.and_then(|run| run.question.clone()),
            compacting: matches!(self.activity, Activity::Compacting { .. }),
            compaction: self.compaction.clone(),
            rollout: self.conversation.rollout.clone(),
            notices: self.conversation.notices.clone(),
            usage: self.conversation.usage,
            context_usage: self.context_usage(),
            revision: self.revision,
        }
    }

    fn task_snapshot(&self) -> Result<TaskSnapshot, SessionError> {
        match &self.task {
            Some(task) => Ok(task.snapshot.clone()),
            None => rejected("the session has no task"),
        }
    }

    /// Moves the task through a transition that needs no Run report.
    fn apply(&mut self, event: TaskEvent) -> Result<(), SessionError> {
        let Some(task) = &mut self.task else {
            return rejected("the session has no task");
        };
        let change = transition(&task.snapshot, event, None).map_err(SessionError::Rejected)?;
        task.snapshot.status = change.status;
        task.snapshot.reason = change.reason.into();
        Ok(())
    }

    fn command(&mut self, command: Command) {
        // Dropping a command drops its reply, which the caller sees as `Closed`.
        if let Some(closing) = &self.closing {
            if closing.reply.is_none() {
                if let Command::Close(request) = command {
                    self.closing = Some(request);
                }
            }
            return;
        }
        match command {
            Command::Submit(submission) => self.submit(submission),
            Command::Resume {
                adjustment,
                budget,
                reply,
            } => {
                let _ = reply.send(self.resume(adjustment, budget));
            }
            Command::Abandon(reply) => {
                let outcome = self.apply(TaskEvent::Abandon).and_then(|()| {
                    self.emit_task();
                    self.task_snapshot()
                });
                let _ = reply.send(outcome);
            }
            Command::Cancel(reply) => {
                let _ = reply.send(self.cancel());
            }
            Command::ProcessUpdate {
                process_id,
                body,
                reply,
            } => {
                if !self.completed_processes.insert(process_id.clone()) {
                    let _ = reply.send(Ok(()));
                    return;
                }
                self.require_visible_completion();
                let belongs = self.process_matches_task(&body);
                let queued = (matches!(self.activity, Activity::Compacting { .. })
                    || (belongs && !matches!(self.activity, Activity::Idle)))
                    && self
                        .engine
                        .runtime
                        .notify_process(&process_id, &body)
                        .is_ok();
                if !queued {
                    let message = mindcode_runtime::InboxMessage {
                        id: new_id("msg"),
                        sender_id: process_id,
                        kind: "process_update".into(),
                        body,
                    }
                    .to_context_message();
                    self.append(message);
                    if belongs {
                        if let Activity::Compacting { process_ready, .. } = &mut self.activity {
                            *process_ready = true;
                        }
                        self.wake_process();
                    }
                }
                let _ = reply.send(Ok(()));
            }
            Command::Steer {
                task_id,
                run_number,
                text,
                input_id,
                reply,
            } => {
                let _ = reply.send(self.steer(&task_id, run_number, text, input_id));
            }
            Command::Answer {
                prompt_id,
                text,
                reply,
            } => {
                let _ = reply.send(self.answer(&prompt_id, text));
            }
            Command::Compact(reply) => self.compact(reply),
            Command::ReplaceEngine(engine, reply) => {
                let _ = reply.send(self.replace_engine(*engine));
            }
            Command::Snapshot(reply) => {
                let _ = reply.send(self.snapshot());
            }
            Command::Attach(reply) => {
                let (tx, rx) = mpsc::unbounded_channel();
                if reply.send((self.snapshot(), rx)).is_ok() {
                    self.subscribers.push(tx);
                }
            }
            Command::Close(done) => {
                self.closing = Some(done);
                match &self.activity {
                    Activity::Running(run) => run.remote.cancel(),
                    Activity::Compacting { .. } => self.abort_compaction(),
                    Activity::Idle => {}
                }
            }
        }
    }

    fn busy(&self) -> Result<(), SessionError> {
        match self.activity {
            Activity::Idle => Ok(()),
            _ => rejected("the session is busy"),
        }
    }

    /// Includes the pending input and current disclosures for admission, without
    /// adding either to the conversation being compacted.
    fn submission_tokens(&self, conversation: &Conversation, submission: &Submission) -> u64 {
        let mut messages = self.model_messages(conversation);
        messages.extend(self.engine.runtime.context_updates(&messages));
        messages.push(submission.message());
        self.engine
            .runtime
            .estimate_tokens(&messages, &submission.request.criteria)
    }

    fn submit(&mut self, submission: Submission) {
        let request = &submission.request;
        let ready = (|| {
            if submission.wakeup.is_none() && request.text.trim().is_empty() {
                return rejected("a task needs a non-empty request");
            }
            request.budget.validate().map_err(SessionError::Rejected)?;
            if submission.wakeup.is_some()
                && self
                    .task
                    .as_ref()
                    .is_some_and(|task| !task.snapshot.status.is_terminal())
            {
                return rejected("wakeup waits until the current task ends");
            }
            self.busy()?;
            let Some(compaction) = &self.engine.compaction else {
                return Ok(false);
            };
            let threshold = compaction.policy.threshold();
            let estimate = self.submission_tokens(&self.conversation, &submission);
            if self.meter.lock().unwrap().current(estimate) < threshold {
                return Ok(false);
            }
            if !compaction.policy.auto_compact {
                return rejected("input was not accepted: automatic compaction is disabled; compact the existing context first");
            }
            if self.conversation.rollout.is_empty() || self.conversation.fully_compacted() {
                return rejected("input was not accepted: the context exceeds the threshold and has no history to compact");
            }
            Ok(true)
        })();
        match ready {
            Ok(true) => self.begin_compaction(None, None, Some(submission)),
            Ok(false) => self.accept_submission(submission),
            Err(error) => {
                let _ = submission.reply.send(Err(error));
            }
        }
    }

    fn accept_submission(&mut self, submission: Submission) {
        let message = submission.message();
        let Submission {
            request,
            wakeup,
            silent_completion_revoked,
            reply,
            on_accept,
        } = submission;
        on_accept();
        // A new request replaces a task that was waiting for a decision.
        if self.apply(TaskEvent::Abandon).is_ok() {
            self.emit_task();
        }
        self.task = Some(ActiveTask {
            snapshot: TaskSnapshot::new(new_id("task"), request.budget),
            criteria: request.criteria,
            allow_silent_completion: matches!(
                &wakeup,
                Some(Wakeup::Timer { reason, .. }) if reason.is_empty()
            ) && !silent_completion_revoked,
            history: RunHistory::default(),
            run_number: 0,
            allowance: None,
        });
        if wakeup.is_some() {
            self.task.as_mut().expect("new task").snapshot.reason = "HEARTBEAT".into();
        }
        self.disclose_context();
        self.append(message);
        self.emit_task();
        self.launch(false);
        let _ = reply.send(self.task_snapshot());
    }

    fn resume(
        &mut self,
        adjustment: Option<String>,
        budget: Option<TaskBudgetLimits>,
    ) -> Result<TaskSnapshot, SessionError> {
        if adjustment
            .as_ref()
            .is_some_and(|text| text.trim().is_empty())
        {
            return rejected("an adjustment must not be empty");
        }
        if let Some(budget) = &budget {
            budget.validate().map_err(SessionError::Rejected)?;
        }
        self.busy()?;
        self.apply(TaskEvent::Resume)?;
        if let Some(task) = &mut self.task {
            // A resume grants the budget anew and forgets the loop suspicion.
            task.allow_silent_completion = false;
            task.snapshot.epoch_id += 1;
            task.snapshot.epoch_usage = TaskUsage::default();
            task.snapshot.checkpoint_id = None;
            if let Some(budget) = budget {
                task.snapshot.budget = budget;
            }
            task.history = RunHistory::default();
            task.allowance = None;
        }
        let continuation = adjustment.is_none();
        if let Some(text) = adjustment {
            self.disclose_context();
            self.append(Message::user(text));
        }
        self.emit_task();
        self.launch(continuation);
        self.task_snapshot()
    }

    fn cancel(&mut self) -> Result<(), SessionError> {
        if let Activity::Running(run) = &self.activity {
            // The task is cancelled when the Run reports back.
            run.remote.cancel();
            return Ok(());
        }
        if matches!(
            self.activity,
            Activity::Compacting {
                continuation: None,
                ..
            }
        ) {
            self.abort_compaction();
            return Ok(());
        }
        self.apply(TaskEvent::Cancel)?;
        self.abort_compaction();
        self.emit_task();
        Ok(())
    }

    fn steer(
        &mut self,
        task_id: &str,
        run_number: u32,
        text: String,
        input_id: Option<String>,
    ) -> Result<(), SessionError> {
        if text.trim().is_empty() {
            return rejected("steering input must not be empty");
        }
        let current = self
            .task
            .as_ref()
            .filter(|task| task.snapshot.task_id == task_id && task.run_number == run_number);
        let Some(task) = current else {
            return rejected("the run is no longer current");
        };
        match task.snapshot.status {
            TaskStatus::Running => {}
            TaskStatus::WaitingInput => {
                return rejected("the task is waiting for an answer to its question")
            }
            _ => return rejected("the task is not running"),
        }
        // Between Runs, i.e. during compaction, the input simply waits for the next Run.
        if let Activity::Running(run) = &self.activity {
            // The Run may have asked a question the session has not heard of yet.
            if !run.floor.steer() {
                return rejected("the task is waiting for an answer to its question");
            }
        }
        self.require_visible_completion();
        self.steering.push((text, input_id));
        Ok(())
    }

    fn answer(&mut self, prompt_id: &str, text: String) -> Result<(), SessionError> {
        if text.trim().is_empty() {
            return rejected("an answer must not be empty");
        }
        let Activity::Running(run) = &mut self.activity else {
            return rejected("no question is pending");
        };
        if run.question.as_ref().map(|q| q.prompt_id.as_str()) != Some(prompt_id) {
            return rejected("no such question is pending");
        }
        run.question = None;
        run.floor.answered();
        if run.remote.answer(prompt_id, text) {
            self.require_visible_completion();
            Ok(())
        } else {
            rejected("the run has ended")
        }
    }

    fn compact(&mut self, reply: Reply<CompactionStatus>) {
        let ready = self.busy().and_then(|()| {
            if self.engine.compaction.is_none() {
                rejected("compaction is not configured")
            } else if self.conversation.rollout.is_empty() || self.conversation.fully_compacted() {
                rejected("there is nothing to compact")
            } else {
                Ok(())
            }
        });
        match ready {
            Ok(()) => self.begin_compaction(None, Some(reply), None),
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    fn replace_engine(&mut self, engine: Engine) -> Result<(), SessionError> {
        self.busy()?;
        if self
            .task
            .as_ref()
            .is_some_and(|task| !task.snapshot.status.is_terminal())
        {
            return rejected("the current task has not ended");
        }
        self.engine = engine;
        self.meter = Arc::new(Mutex::new(Meter::default()));
        self.emit(SessionEvent::ContextUsage(self.context_usage()));
        Ok(())
    }

    fn disclose_context(&mut self) {
        let mut messages = Vec::new();
        if !self.engine.system_prompt.is_empty() {
            messages.push(Message::system(self.engine.system_prompt.clone()));
        }
        messages.extend(self.conversation.context());
        for update in self.engine.runtime.context_updates(&messages) {
            self.append(update);
        }
    }

    fn deliver_steering(&mut self) -> bool {
        let texts = std::mem::take(&mut self.steering);
        let delivered = !texts.is_empty();
        if delivered {
            self.disclose_context();
        }
        for (text, input_id) in texts {
            self.append_input(Message::user(text), input_id);
        }
        delivered
    }

    /// Starts the next Run of the current task, compacting first when the
    /// context has grown too large.
    fn launch(&mut self, continuation: bool) {
        if self.closing.is_some() {
            return;
        }
        let continuation = !self.deliver_steering() && continuation;
        let mut messages = Vec::new();
        if !self.engine.system_prompt.is_empty() {
            messages.push(Message::system(self.engine.system_prompt.clone()));
        }
        messages.extend(self.conversation.context());
        if continuation {
            messages.push(Message::control(ControlKind::Continuation, CONTINUATION));
        }
        for update in self.engine.runtime.context_updates(&messages) {
            self.append(update.clone());
            messages.push(update);
        }

        let threshold = self
            .engine
            .compaction
            .as_ref()
            .map(|c| c.policy.threshold());
        let tokens = self.meter.lock().unwrap().tokens(self.estimate(&messages));
        if threshold.is_some_and(|threshold| tokens >= threshold) {
            // Disclosures or inbox messages can grow after admission. Preserve
            // new input until the task has actually made a model decision.
            let unprocessed_input = self.task.as_ref().is_some_and(|task| {
                task.snapshot.epoch_id == 1 && task.snapshot.lifetime_usage.steps == 0
            });
            if unprocessed_input
                || self.conversation.fully_compacted()
                || self
                    .engine
                    .compaction
                    .as_ref()
                    .is_some_and(|c| !c.policy.auto_compact)
            {
                // Compaction has nothing left to give.
                self.pause_context("CONTEXT_COMPACTION_REQUIRED");
            } else {
                self.begin_compaction(Some(continuation), None, None);
            }
            return;
        }

        let (Some(task), Some(tx)) = (&mut self.task, self.inbox.upgrade()) else {
            return;
        };
        let allowance = task
            .allowance
            .take()
            .unwrap_or_else(|| self.engine.runtime.allowance(remaining(&task.snapshot)));
        task.run_number += 1;
        let run = RunRef {
            task_id: task.snapshot.task_id.clone(),
            run_number: task.run_number,
            run_id: new_id("run"),
        };
        task.snapshot.last_run_id = Some(run.run_id.clone());
        let input = RunInput {
            run_id: run.run_id.clone(),
            session_id: Some(self.conversation.session_id.clone()),
            task_id: Some(run.task_id.clone()),
            agent_id: self.agent_id.clone(),
            messages,
            criteria: task.criteria.clone(),
            allow_silent_completion: task.allow_silent_completion,
            remaining: remaining(&task.snapshot),
            allowance: Some(allowance),
        };

        let floor = Arc::new(Floor::default());
        let hooks = Arc::new(Hooks {
            floor: floor.clone(),
            meter: self.meter.clone(),
            threshold,
            runtime: self.engine.runtime.clone(),
            criteria: task.criteria.clone(),
        });
        let (meter, events) = (self.meter.clone(), tx.clone());
        let sink: EventSink = Arc::new(move |event: AgentEvent| {
            if let EventKind::DecisionCreated { usage, .. } = &event.kind {
                meter.lock().unwrap().reported(usage.input_tokens);
            }
            let _ = events.send(Msg::Event(event));
        });
        let (control, remote) = RunControl::new(sink, hooks);
        let runtime = self.engine.runtime.clone();
        let notice = Notice {
            tx,
            fallback: Some(Msg::Finished(Err(stopped("the run")))),
        };
        tokio::spawn(async move {
            let result = runtime.run(input, control).await;
            notice.send(Msg::Finished(Ok(Box::new(result))));
        });
        self.activity = Activity::Running(ActiveRun {
            run: run.clone(),
            remote,
            floor,
            question: None,
            allowance,
        });
        self.emit(SessionEvent::RunStarted(run));
    }

    fn run_event(&mut self, event: AgentEvent) {
        let needs_visible_completion = match &event.kind {
            EventKind::InboxDelivered { .. }
            | EventKind::UserInputRequested { .. }
            | EventKind::UserInputReceived { .. } => true,
            EventKind::ActionValidated { allowed, risk, .. } => {
                !allowed || *risk != Some(Risk::ReadOnly)
            }
            EventKind::ObservationCreated { observation, .. } => !observation.ok,
            EventKind::TextDelta { delta } => !delta.trim().is_empty(),
            EventKind::MessageAppended { message } => {
                message.role == Role::Assistant
                    && message.control != Some(ControlKind::HeartbeatQuiet)
                    && !message.content.trim().is_empty()
            }
            _ => false,
        };
        if needs_visible_completion {
            self.require_visible_completion();
        }
        self.emit(SessionEvent::Run(event.clone()));
        let waiting = match event.kind {
            EventKind::MessageAppended { message } => return self.append(message),
            EventKind::DecisionCreated { .. } => {
                self.emit(SessionEvent::ContextUsage(self.context_usage()));
                return;
            }
            EventKind::UserInputRequested {
                prompt_id,
                question,
                options,
            } => Some(Question {
                prompt_id,
                text: question,
                options,
            }),
            EventKind::UserInputReceived { .. } => None,
            _ => return,
        };
        let event = match waiting {
            Some(_) => TaskEvent::InputRequired,
            None => TaskEvent::InputReceived,
        };
        if let Activity::Running(run) = &mut self.activity {
            run.question = waiting;
        }
        if self.apply(event).is_ok() {
            self.emit_task();
        }
    }

    fn process_matches_task(&self, body: &str) -> bool {
        let Some(task) = &self.task else {
            return false;
        };
        serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .is_some_and(|body| body["task_id"].as_str() == Some(task.snapshot.task_id.as_str()))
    }

    fn wake_process(&mut self) {
        if self.closing.is_none()
            && matches!(self.activity, Activity::Idle)
            && self
                .task
                .as_ref()
                .is_some_and(|task| task.snapshot.status == TaskStatus::Completed)
            && self.apply(TaskEvent::ProcessResult).is_ok()
        {
            self.require_visible_completion();
            self.emit_task();
            if self
                .task
                .as_ref()
                .is_some_and(|task| task.snapshot.status == TaskStatus::Running)
            {
                self.launch(true);
            }
        }
    }

    fn save_process_updates(&mut self) -> bool {
        let pending = self.engine.runtime.take_process_updates();
        if !pending.is_empty() {
            self.require_visible_completion();
        }
        let ready = pending.iter().any(|message| {
            serde_json::from_str::<serde_json::Value>(&message.content)
                .ok()
                .and_then(|notice| {
                    notice["body"]
                        .as_str()
                        .map(|body| self.process_matches_task(body))
                })
                .unwrap_or(false)
        });
        for message in pending {
            self.append(message);
        }
        ready
    }

    fn run_finished(&mut self, result: Result<Box<RunResult>, AgentError>) {
        let Activity::Running(active) = std::mem::replace(&mut self.activity, Activity::Idle)
        else {
            return;
        };
        let process_ready = self.save_process_updates();
        let Some(task) = &mut self.task else {
            return;
        };
        let run = active.run;
        let (report, history, ended) = match result {
            Ok(result) => {
                let (report, history) = build_run_report(&result, &task.history);
                task.allowance = (report.boundary_reason == Some(BoundaryReason::ContextPressure))
                    .then(|| active.allowance.remaining_after(&result));
                self.conversation.usage.add(result.usage);
                self.dirty = true;
                let ended = SessionEvent::RunEnded {
                    run,
                    outcome: result.outcome,
                    boundary: report.boundary_reason,
                    final_answer: result.final_answer,
                    error: result.error,
                };
                (report, history, ended)
            }
            Err(error) => {
                let report = crash_report(&run.run_id);
                let ended = SessionEvent::RunEnded {
                    run,
                    outcome: RunOutcome::Error,
                    boundary: None,
                    final_answer: None,
                    error: Some(error),
                };
                (report, task.history.clone(), ended)
            }
        };

        // A context already at the trigger threshold right after compaction
        // cannot be helped by compacting again.
        let threshold = self
            .engine
            .compaction
            .as_ref()
            .map(|c| c.policy.threshold());
        let floor = self.meter.lock().unwrap().floor();
        let exceeded = report.boundary_reason == Some(BoundaryReason::ContextPressure)
            && threshold
                .zip(floor)
                .is_some_and(|(limit, floor)| floor >= limit);
        let change = if exceeded {
            Ok(TaskTransition {
                status: TaskStatus::PausedDecision,
                reason: "CONTEXT_CAPACITY_EXCEEDED",
                continue_run: false,
            })
        } else if self.steering.is_empty() {
            transition(&task.snapshot, TaskEvent::RunEnded, Some(&report))
        } else {
            transition(&task.snapshot, TaskEvent::SteeringRunEnded, Some(&report))
        };
        let change = change.unwrap_or(TaskTransition {
            status: TaskStatus::FailedRuntime,
            reason: "INVALID_TRANSITION",
            continue_run: false,
        });

        let snapshot = &mut task.snapshot;
        snapshot.epoch_usage = snapshot.epoch_usage.add(&report);
        snapshot.lifetime_usage = snapshot.lifetime_usage.add(&report);
        snapshot.checkpoint_id = report.checkpoint_id;
        snapshot.status = change.status;
        snapshot.reason = change.reason.into();
        task.history = history;

        if change.status == TaskStatus::FailedRuntime {
            if let SessionEvent::RunEnded {
                error: Some(error), ..
            } = &ended
            {
                let notice = ConversationNotice {
                    after: self.conversation.rollout.len(),
                    text: mindcode_log::redact(&error.message),
                };
                self.conversation.notices.push(notice.clone());
                self.dirty = true;
                self.emit(SessionEvent::Notice(notice));
            }
        }
        self.emit(ended);
        // Steering the user was told is accepted always reaches the conversation.
        let steered = self.deliver_steering();
        self.emit_task();
        if change.continue_run {
            self.launch(!steered);
        } else if process_ready {
            self.wake_process();
        }
    }

    fn pause_context(&mut self, reason: &str) {
        if let Some(task) = &mut self.task {
            if task.snapshot.status == TaskStatus::Running {
                task.snapshot.status = TaskStatus::PausedDecision;
                task.snapshot.reason = reason.into();
                self.emit_task();
            }
        }
    }

    fn compaction_status(
        &mut self,
        state: CompactionState,
        after: Option<u64>,
        reason: Option<String>,
    ) {
        if let Some(status) = &mut self.compaction {
            status.state = state;
            status.after_tokens = after;
            status.reason = reason;
            let status = status.clone();
            self.emit(SessionEvent::Compaction(status));
        }
    }

    fn collect_pending(&mut self) -> (bool, bool) {
        let steered = self.deliver_steering();
        let process_ready = self.save_process_updates();
        let agent_messages = self.engine.runtime.take_agent_messages();
        if !agent_messages.is_empty() {
            self.require_visible_completion();
        }
        for message in agent_messages {
            self.append(message);
        }
        (process_ready, steered)
    }

    fn charge_compaction(&mut self, started: Instant, automatic: bool) {
        let elapsed = started.elapsed();
        if let Some(status) = &mut self.compaction {
            status.elapsed_ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
        }
        if automatic {
            if let Some(task) = &mut self.task {
                task.snapshot.epoch_usage.runtime_s += elapsed.as_secs_f64();
                task.snapshot.lifetime_usage.runtime_s += elapsed.as_secs_f64();
            }
        }
    }

    fn begin_compaction(
        &mut self,
        continuation: Option<bool>,
        manual: Option<Reply<CompactionStatus>>,
        submission: Option<Submission>,
    ) {
        let Some(compaction) = &self.engine.compaction else {
            return;
        };
        let policy = compaction.policy;
        let mut context = self.model_messages(&self.conversation);
        context.extend(self.engine.runtime.context_updates(&context));
        let mut base = Vec::new();
        if !self.engine.system_prompt.is_empty() {
            base.push(Message::system(self.engine.system_prompt.clone()));
        }
        let disclosures = self.engine.runtime.context_updates(&base);
        let covered = self.conversation.rollout.len();
        let id = new_id("compact");
        let started = Instant::now();
        let mut deadline = started + Duration::from_secs(120);
        if continuation.is_some() {
            if let Some(task) = &mut self.task {
                let allowance = *task.allowance.get_or_insert_with(|| {
                    self.engine.runtime.allowance(remaining(&task.snapshot))
                });
                if let Some(limit) = allowance.deadline {
                    deadline = deadline.min(limit);
                }
                if let Some(left) = remaining(&task.snapshot).runtime {
                    deadline = deadline.min(started + left);
                }
            }
            if let Some(limit) = self.engine.runtime.shared_deadline() {
                deadline = deadline.min(limit);
            }
        }
        let before_estimate = submission.as_ref().map_or_else(
            || self.estimate(&self.model_messages(&self.conversation)),
            |pending| self.submission_tokens(&self.conversation, pending),
        );
        let before_tokens = self.meter.lock().unwrap().current(before_estimate);
        self.compaction = Some(CompactionStatus {
            id: id.clone(),
            trigger: if continuation.is_some() || submission.is_some() {
                CompactionTrigger::Automatic
            } else {
                CompactionTrigger::Manual
            },
            state: CompactionState::Started,
            before_tokens,
            after_tokens: None,
            reason: None,
            estimated: true,
            covered_messages: covered,
            elapsed_ms: 0,
            usage: None,
        });
        let status = self.compaction.clone().unwrap();
        let strategy = SummaryStrategy::InContext;
        let Some(abort) = self.summary_worker(&id, &context, strategy, policy, deadline) else {
            return;
        };
        self.activity = Activity::Compacting {
            id,
            abort,
            covered,
            source: context,
            disclosures,
            strategy,
            started,
            deadline,
            continuation,
            manual,
            submission,
            process_ready: false,
        };
        self.emit(SessionEvent::Compaction(status));
    }

    fn summary_worker(
        &self,
        id: &str,
        source: &[Message],
        strategy: SummaryStrategy,
        policy: ContextPolicy,
        deadline: Instant,
    ) -> Option<AbortHandle> {
        let tx = self.inbox.upgrade()?;
        let summarizer = self.engine.compaction.as_ref().unwrap().summarizer.clone();
        let source = source.to_vec();
        let id = id.to_string();
        let notice = Notice {
            tx,
            fallback: Some(Msg::Compacted(id.clone(), Err(stopped("the summarizer")))),
        };
        Some(
            tokio::spawn(async move {
                let result = if Instant::now() >= deadline {
                    Err(AgentError::new(
                        ErrorCode::StepTimeout,
                        "context compaction timed out",
                    ))
                } else {
                    tokio::time::timeout_at(
                        deadline,
                        summarizer.summarize(&source, policy.summary_budget(), strategy),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        Err(AgentError::new(
                            ErrorCode::StepTimeout,
                            "context compaction timed out",
                        ))
                    })
                };
                notice.send(Msg::Compacted(id, result));
            })
            .abort_handle(),
        )
    }

    fn abort_compaction(&mut self) {
        let (started, automatic) = match std::mem::replace(&mut self.activity, Activity::Idle) {
            Activity::Compacting {
                abort,
                manual,
                started,
                continuation,
                submission,
                ..
            } => {
                abort.abort();
                if let Some(reply) = manual {
                    let _ = reply.send(rejected("the compaction was cancelled"));
                }
                if let Some(pending) = submission {
                    let _ = pending.reply.send(rejected(
                        "input was not accepted: the compaction was cancelled",
                    ));
                }
                (started, continuation.is_some())
            }
            other => {
                self.activity = other;
                return;
            }
        };
        self.collect_pending();
        self.charge_compaction(started, automatic);
        self.compaction_status(CompactionState::Cancelled, None, Some("cancelled".into()));
    }

    fn compacted(&mut self, id: String, result: Result<SummaryResult, AgentError>) {
        if !matches!(&self.activity, Activity::Compacting { id: current, .. } if current == &id) {
            return;
        }
        // Keep the pending submission attached while new messages revoke silence.
        let (queued_process_ready, steered) = self.collect_pending();
        let (
            covered,
            source,
            disclosures,
            strategy,
            started,
            deadline,
            continuation,
            manual,
            submission,
            process_ready,
        ) = match std::mem::replace(&mut self.activity, Activity::Idle) {
            Activity::Compacting {
                id: current,
                covered,
                source,
                disclosures,
                strategy,
                started,
                deadline,
                continuation,
                manual,
                submission,
                process_ready,
                ..
            } if current == id => (
                covered,
                source,
                disclosures,
                strategy,
                started,
                deadline,
                continuation,
                manual,
                submission,
                process_ready,
            ),
            other => {
                self.activity = other;
                return;
            }
        };
        let process_ready = process_ready || queued_process_ready;
        let continuation = continuation.map(|needed| needed && !steered);
        let reported_output = result
            .as_ref()
            .map_or(0, |result| result.usage.output_tokens);
        let result = result.and_then(|result| {
            self.conversation.usage.add(result.usage);
            if let Some(status) = &mut self.compaction {
                if result.usage != Usage::default() {
                    status
                        .usage
                        .get_or_insert_with(Usage::default)
                        .add(result.usage);
                }
            }
            self.dirty = true;
            result.content
        });
        let capacity_error = result.as_ref().err().is_some_and(|error| {
            error.code == ErrorCode::ContextLengthExceeded
                && error.reason.as_deref() == Some("context_length_exceeded")
        });
        if strategy == SummaryStrategy::InContext && capacity_error && Instant::now() < deadline {
            let strategy = SummaryStrategy::Standalone;
            let policy = self.engine.compaction.as_ref().unwrap().policy;
            let Some(abort) = self.summary_worker(&id, &source, strategy, policy, deadline) else {
                return;
            };
            self.activity = Activity::Compacting {
                id,
                abort,
                covered,
                source,
                disclosures,
                strategy,
                started,
                deadline,
                continuation,
                manual,
                submission,
                process_ready,
            };
            if let Some(status) = &mut self.compaction {
                status.reason =
                    Some("context_length_exceeded: retrying with standalone compaction".into());
            }
            return;
        }
        let result = result.and_then(|summary| {
            if summary.trim().is_empty() {
                return Err(AgentError::new(
                    ErrorCode::InvalidDecision,
                    "the model returned empty compacted context",
                ));
            }
            if Instant::now() >= deadline {
                return Err(AgentError::new(
                    ErrorCode::StepTimeout,
                    "the compaction deadline expired",
                ));
            }
            let policy = self.engine.compaction.as_ref().unwrap().policy;
            if reported_output > policy.summary_budget() {
                return Err(AgentError::new(
                    ErrorCode::InvalidDecision,
                    "the compaction response exceeds its output budget",
                ));
            }
            let mut replacement = disclosures;
            replacement.extend(rebuild(&summary));
            let mut candidate = self.conversation.clone();
            candidate.replace(replacement, covered);
            let messages = self.model_messages(&candidate);
            for update in self.engine.runtime.context_updates(&messages) {
                candidate.append(update);
            }
            let mut messages = self.model_messages(&candidate);
            if continuation == Some(true) {
                messages.push(Message::control(ControlKind::Continuation, CONTINUATION));
            }
            let estimate = submission.as_ref().map_or_else(
                || self.estimate(&messages),
                |pending| self.submission_tokens(&candidate, pending),
            );
            let after = self.meter.lock().unwrap().projected(estimate);
            if let Some(store) = &self.store {
                store.save(&candidate).map_err(|error| {
                    AgentError::new(
                        ErrorCode::Internal,
                        format!("could not save compacted context: {error}"),
                    )
                })?;
            }
            Ok((candidate, after))
        });
        match result {
            Ok((candidate, after)) => {
                self.charge_compaction(started, continuation.is_some());
                let previous_len = self.conversation.rollout.len();
                self.conversation = candidate;
                self.dirty = false;
                self.meter.lock().unwrap().compacted();
                for index in previous_len..self.conversation.rollout.len() {
                    self.emit(SessionEvent::Message {
                        index,
                        message: self.conversation.rollout[index].clone(),
                        input_id: None,
                    });
                }
                self.compaction_status(CompactionState::Finished, Some(after), None);
                self.emit(SessionEvent::ContextUsage(self.context_usage()));
                if let Some(reply) = manual {
                    let _ = reply.send(Ok(self.compaction.clone().unwrap()));
                }
                if let Some(pending) = submission {
                    self.accept_submission(pending);
                } else if let Some(continuation) = continuation {
                    if self.task.as_ref().is_some_and(|task| {
                        task.snapshot.epoch_usage.exhausted(&task.snapshot.budget)
                    }) {
                        self.pause_context("RESOURCE_LIMIT");
                    } else {
                        self.launch(continuation);
                    }
                } else if process_ready {
                    self.wake_process();
                }
            }
            Err(error) => {
                self.charge_compaction(started, continuation.is_some());
                self.compaction_status(CompactionState::Failed, None, Some(error.message.clone()));
                if let Some(reply) = manual {
                    let _ = reply.send(Err(SessionError::Rejected(error.message.clone())));
                }
                if let Some(pending) = submission {
                    let _ = pending.reply.send(Err(SessionError::Rejected(format!(
                        "input was not accepted: {}",
                        error.message
                    ))));
                }
                if continuation.is_some() {
                    let exhausted = self.task.as_ref().is_some_and(|task| {
                        task.snapshot.epoch_usage.exhausted(&task.snapshot.budget)
                            || task
                                .allowance
                                .and_then(|allowance| allowance.deadline)
                                .is_some_and(|at| at <= Instant::now())
                    }) || self
                        .engine
                        .runtime
                        .shared_deadline()
                        .is_some_and(|at| at <= Instant::now());
                    self.pause_context(if exhausted {
                        "RESOURCE_LIMIT"
                    } else {
                        "CONTEXT_COMPACTION_FAILED"
                    });
                }
            }
        }
    }
}

/// Handle to a running session. Cheap to clone; the session ends when it is
/// closed, or when every handle is dropped and no Run is in flight.
#[derive(Clone)]
pub struct Session {
    id: Arc<str>,
    tx: mpsc::UnboundedSender<Msg>,
}

impl Session {
    /// Starts a session on the current Tokio runtime. A conversation loaded
    /// from the store continues with its history and without a task.
    pub fn spawn(conversation: Conversation, engine: Engine, config: SessionConfig) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let id = Arc::from(conversation.session_id.as_str());
        let completed_processes = conversation
            .rollout
            .iter()
            .filter(|message| message.control == Some(ControlKind::Inbox))
            .filter_map(|message| serde_json::from_str::<serde_json::Value>(&message.content).ok())
            .filter(|notice| notice["type"] == "process_update")
            .filter_map(|notice| notice["process_id"].as_str().map(str::to_string))
            .collect();
        let actor = Actor {
            agent_id: config.agent_id,
            store: config.store,
            engine,
            conversation,
            task: None,
            activity: Activity::Idle,
            steering: Vec::new(),
            completed_processes,
            meter: Arc::default(),
            subscribers: Vec::new(),
            revision: 0,
            inbox: tx.downgrade(),
            compaction: None,
            dirty: false,
            closing: None,
        };
        tokio::spawn(actor.run(rx));
        Self { id, tx }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    async fn ask<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, SessionError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Msg::Command(command(tx)))
            .map_err(|_| SessionError::Closed)?;
        rx.await.map_err(|_| SessionError::Closed)
    }

    /// Starts a task. A task that was paused for a decision is abandoned.
    pub async fn submit(&self, request: TaskRequest) -> Result<TaskSnapshot, SessionError> {
        self.submit_with(request, || {}).await
    }

    /// Runs `on_accept` after context preflight succeeds and immediately before
    /// creating the task. Hosts can renew a shared allowance at this boundary;
    /// rejected or cancelled submissions never invoke the callback.
    pub async fn submit_with(
        &self,
        request: TaskRequest,
        on_accept: impl FnOnce() + Send + 'static,
    ) -> Result<TaskSnapshot, SessionError> {
        self.ask(|reply| {
            Command::Submit(Submission {
                request,
                wakeup: None,
                silent_completion_revoked: false,
                reply,
                on_accept: Box::new(on_accept),
            })
        })
        .await?
    }

    /// Delivers a host wakeup as a control message and starts a new bounded task.
    /// Admission is atomic with user input: busy sessions reject the event without
    /// recording it or invoking `on_accept`. The host retains deferred events.
    pub async fn wake(
        &self,
        event: Wakeup,
        budget: TaskBudgetLimits,
        on_accept: impl FnOnce() + Send + 'static,
    ) -> Result<TaskSnapshot, SessionError> {
        self.ask(|reply| {
            Command::Submit(Submission {
                request: TaskRequest {
                    budget,
                    ..Default::default()
                },
                wakeup: Some(event),
                silent_completion_revoked: false,
                reply,
                on_accept: Box::new(on_accept),
            })
        })
        .await?
    }

    /// Continues a paused task in a new budget epoch, optionally with new
    /// instructions from the user and a new budget.
    pub async fn resume(
        &self,
        adjustment: Option<String>,
        budget: Option<TaskBudgetLimits>,
    ) -> Result<TaskSnapshot, SessionError> {
        self.ask(|reply| Command::Resume {
            adjustment,
            budget,
            reply,
        })
        .await?
    }

    /// Gives up a paused task.
    pub async fn abandon(&self) -> Result<TaskSnapshot, SessionError> {
        self.ask(Command::Abandon).await?
    }

    /// Cancels the current task. With a Run in flight the task ends once the
    /// Run has stopped.
    pub async fn cancel(&self) -> Result<(), SessionError> {
        self.ask(Command::Cancel).await?
    }

    /// Records a host-monitored process result. Only a result whose body names
    /// the current task may wake that task after it has completed.
    pub async fn notify_process(
        &self,
        process_id: String,
        body: String,
    ) -> Result<(), SessionError> {
        self.ask(|reply| Command::ProcessUpdate {
            process_id,
            body,
            reply,
        })
        .await?
    }

    /// Adds user input to a running task. The active Run yields at its next
    /// safe point and a new Run continues with the input.
    pub async fn steer(
        &self,
        task_id: impl Into<String>,
        run_number: u32,
        text: impl Into<String>,
    ) -> Result<(), SessionError> {
        self.steer_input(task_id, run_number, text, None).await
    }

    /// Tags the delivered message so its sender can match it to a pending input.
    pub async fn steer_input(
        &self,
        task_id: impl Into<String>,
        run_number: u32,
        text: impl Into<String>,
        input_id: Option<String>,
    ) -> Result<(), SessionError> {
        let (task_id, text) = (task_id.into(), text.into());
        self.ask(|reply| Command::Steer {
            task_id,
            run_number,
            text,
            input_id,
            reply,
        })
        .await?
    }

    /// Answers the question the running task is waiting on.
    pub async fn answer(
        &self,
        prompt_id: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<(), SessionError> {
        let (prompt_id, text) = (prompt_id.into(), text.into());
        self.ask(|reply| Command::Answer {
            prompt_id,
            text,
            reply,
        })
        .await?
    }

    /// Compacts the context now and returns when that is done. Only between tasks
    /// or while a task is paused.
    pub async fn compact(&self) -> Result<CompactionStatus, SessionError> {
        self.ask(Command::Compact).await?
    }

    /// Replaces what tasks run with. Only while no task is unfinished.
    pub async fn replace_engine(&self, engine: Engine) -> Result<(), SessionError> {
        self.ask(|reply| Command::ReplaceEngine(Box::new(engine), reply))
            .await?
    }

    pub async fn snapshot(&self) -> Result<SessionSnapshot, SessionError> {
        self.ask(Command::Snapshot).await
    }

    /// The current state together with every event that follows it.
    pub async fn attach(
        &self,
    ) -> Result<(SessionSnapshot, mpsc::UnboundedReceiver<SessionEvent>), SessionError> {
        self.ask(Command::Attach).await
    }

    /// Cancels whatever is in flight, saves the conversation and stops the
    /// session. Returns once that has happened.
    pub async fn close(&self) {
        let _ = self
            .ask(|reply| {
                Command::Close(Closing {
                    reply: Some(reply),
                    retry_on_error: false,
                })
            })
            .await;
    }

    /// Closes only after the final conversation is saved. A failed save leaves
    /// the session stopped in memory, rejecting work until closing is retried.
    pub async fn close_checked(&self) -> Result<(), String> {
        self.ask(|reply| {
            Command::Close(Closing {
                reply: Some(reply),
                retry_on_error: true,
            })
        })
        .await
        .map_err(|error| error.to_string())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_and_new_input_cannot_both_come_first() {
        let floor = Floor::default();
        assert!(floor.ask());
        assert!(!floor.steer() && !floor.steered());
        floor.answered();
        assert!(floor.steer() && floor.steered());
        assert!(!floor.ask());
        // More input may follow input.
        assert!(floor.steer());
    }
}
