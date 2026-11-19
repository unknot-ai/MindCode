//! One session served to any number of ACP connections. Everything here
//! runs on the owner's local task set, so shared state needs no locks.

use crate::approval::{self, Ask};
use crate::assemble::{self, Assembler};
use crate::projection::{meta, Audience, Out, View};
use crate::team;
use agent_client_protocol::{self as acp, Client as _};
use mindcode_acp::ext;
use mindcode_config::{Approval, Config, ModelChoice};
use mindcode_core::{format_question, EventKind, TaskSnapshot, TaskStatus};
use mindcode_log::SessionLog;
use mindcode_session::{
    CompactionState, CompactionStatus, Question, RunRef, Session, SessionError, SessionEvent,
    SessionSnapshot, TaskRequest, Wakeup,
};
use mindcode_trace::TraceWriter;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::task::spawn_local;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

fn refused(reason: impl Display) -> acp::Error {
    acp::Error::new(-32602, reason.to_string())
}

fn failed(reason: impl Display) -> acp::Error {
    acp::Error::new(-32603, reason.to_string())
}

fn rejected(error: SessionError) -> acp::Error {
    match error {
        SessionError::Rejected(reason) => refused(reason),
        SessionError::Closed => failed("the session is closed"),
    }
}

fn raw(value: &impl Serialize) -> Arc<serde_json::value::RawValue> {
    serde_json::value::to_raw_value(value)
        .expect("extension payloads are plain data")
        .into()
}

fn parse<T: DeserializeOwned>(params: &serde_json::value::RawValue) -> acp::Result<T> {
    serde_json::from_str(params.get()).map_err(refused)
}

/// One connected client.
struct Peer {
    id: u64,
    conn: OnceCell<acp::AgentSideConnection>,
    /// The client understands `_mindcode/ask_user`.
    interactions: Cell<bool>,
    question_options: Cell<bool>,
    /// The client has opened the session and receives its updates.
    attached: Cell<bool>,
}

impl Peer {
    fn conn(&self) -> &acp::AgentSideConnection {
        self.conn.get().expect("set before the peer is used")
    }

    async fn update(&self, session_id: &str, update: acp::SessionUpdate) {
        let notification = acp::SessionNotification::new(session_id.to_string(), update);
        // A client that is gone is removed when its connection ends.
        let _ = self.conn().session_notification(notification).await;
    }

    async fn run_started(&self, session_id: &str, run: &RunRef, automatic: bool) {
        let notice = ext::RunNotice {
            session_id: session_id.to_string(),
            task_id: run.task_id.clone(),
            run_number: run.run_number,
            automatic,
        };
        let notification = acp::ExtNotification::new(ext::RUN, raw(&notice));
        let _ = self.conn().ext_notification(notification).await;
    }

    async fn permission_closed(&self, session_id: &str, request_id: &str) {
        let notice = ext::PermissionClosed {
            session_id: session_id.to_string(),
            request_id: request_id.to_string(),
        };
        let notification = acp::ExtNotification::new(ext::PERMISSION_CLOSED, raw(&notice));
        let _ = self.conn().ext_notification(notification).await;
    }
}

/// A permission prompt that nobody has answered yet.
struct Pending {
    request: acp::RequestPermissionRequest,
    answers: mpsc::UnboundedSender<bool>,
    /// The clients that are looking at the prompt.
    asking: BTreeSet<u64>,
}

struct State {
    peers: BTreeMap<u64, Rc<Peer>>,
    stopping: bool,
    stop_peer: Option<u64>,
    conversation_closed: bool,
    shutdown_done: bool,
    stop_complete: bool,
    next_peer: u64,
    /// The client whose prompt is being answered.
    driver: Option<u64>,
    /// Session events applied so far, comparable to a snapshot's revision.
    revision: u64,
    task: Option<TaskSnapshot>,
    run: Option<RunRef>,
    question: Option<Question>,
    /// The question the driver has been asked or has answered.
    asked: Option<String>,
    /// The Run the driver has been told about.
    announced: Option<String>,
    /// Why the last Run failed.
    failure: Option<String>,
    view: View,
    context_usage: mindcode_session::ContextUsage,
    compaction: Option<CompactionStatus>,
    compaction_requested: bool,
    approvals: BTreeMap<String, Pending>,
    choice: ModelChoice,
    approval: Approval,
}

impl State {
    fn attached(&self) -> Vec<Rc<Peer>> {
        self.peers
            .values()
            .filter(|peer| peer.attached.get())
            .cloned()
            .collect()
    }
}

/// What the client driving a prompt does next.
enum Step {
    Wait,
    Ask(ext::AskUser),
    Done(acp::Result<acp::StopReason>),
}

pub(crate) struct Hub {
    session_id: String,
    root: PathBuf,
    session: Session,
    assembler: Assembler,
    config: RefCell<Config>,
    log: SessionLog,
    trace: TraceWriter,
    history_dir: PathBuf,
    state: RefCell<State>,
    /// Signals every change that a waiting prompt or the idle timer cares about.
    changed: watch::Sender<()>,
}

/// Marks a client as the one being answered for as long as its prompt runs.
struct Turn<'a> {
    hub: &'a Hub,
    peer: u64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.hub.release(self.peer);
    }
}

struct CompactRequest<'a>(&'a Hub);

impl Drop for CompactRequest<'_> {
    fn drop(&mut self) {
        self.0.state.borrow_mut().compaction_requested = false;
        self.0.changed.send_replace(());
    }
}

impl Hub {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        root: PathBuf,
        session: Session,
        snapshot: SessionSnapshot,
        assembler: Assembler,
        config: Config,
        choice: ModelChoice,
        log: SessionLog,
        trace: TraceWriter,
        history_dir: PathBuf,
    ) -> Self {
        let state = State {
            peers: BTreeMap::new(),
            stopping: false,
            stop_peer: None,
            conversation_closed: false,
            shutdown_done: false,
            stop_complete: false,
            next_peer: 0,
            driver: None,
            revision: snapshot.revision,
            task: snapshot.task,
            run: snapshot.run,
            question: snapshot.question,
            asked: None,
            announced: None,
            failure: None,
            view: {
                let mut view = View::new(snapshot.rollout);
                view.set_notices(snapshot.notices);
                view
            },
            context_usage: snapshot.context_usage,
            compaction: snapshot.compaction,
            compaction_requested: false,
            approvals: BTreeMap::new(),
            choice,
            approval: config.approval,
        };
        Self {
            session_id: snapshot.session_id,
            root,
            session,
            assembler,
            config: RefCell::new(config),
            log,
            trace,
            history_dir,
            state: RefCell::new(state),
            changed: watch::channel(()).0,
        }
    }

    fn record(&self, kind: &str, fields: Value) {
        // Diagnostics must not get in the way of the session.
        let _ = self.log.record(kind, fields);
    }

    fn release(&self, peer: u64) {
        let mut state = self.state.borrow_mut();
        if state.driver == Some(peer) {
            state.driver = None;
            state.asked = None;
            state.announced = None;
        }
        drop(state);
        self.changed.send_replace(());
    }

    async fn send(&self, outs: Vec<Out>) {
        if outs.is_empty() {
            return;
        }
        let (peers, driver) = {
            let state = self.state.borrow();
            (state.attached(), state.driver)
        };
        for out in outs {
            for peer in &peers {
                let drives = driver == Some(peer.id);
                let skip = match out.audience {
                    Audience::All => false,
                    Audience::Watchers => drives,
                    Audience::Unasked => drives && peer.interactions.get(),
                };
                if !skip {
                    peer.update(&self.session_id, out.update.clone()).await;
                }
            }
        }
    }

    /// Applies one session event: clients see it, the logs keep it.
    async fn apply(&self, event: SessionEvent) {
        let outs = match event {
            SessionEvent::Message {
                message, input_id, ..
            } => self
                .state
                .borrow_mut()
                .view
                .message(message, input_id.as_deref()),
            SessionEvent::Run(event) => {
                let _ = self.trace.append(&event);
                let _ = self.log.run_event(&event);
                let mut state = self.state.borrow_mut();
                match &event.kind {
                    EventKind::UserInputRequested {
                        prompt_id,
                        question,
                        options,
                    } => {
                        state.question = Some(Question {
                            prompt_id: prompt_id.clone(),
                            text: question.clone(),
                            options: options.clone(),
                        });
                    }
                    EventKind::UserInputReceived { .. } => state.question = None,
                    _ => {}
                }
                state.view.event(&event.kind)
            }
            SessionEvent::RunStarted(run) => {
                self.record(
                    "run_started",
                    json!({"task_id": run.task_id, "run_id": run.run_id, "run_number": run.run_number}),
                );
                let (peers, automatic) = {
                    let mut state = self.state.borrow_mut();
                    state.run = Some(run.clone());
                    state.failure = None;
                    state.announced = state.driver.map(|_| run.run_id.clone());
                    let automatic = state.driver.is_none()
                        && state.task.as_ref().is_some_and(|task| {
                            matches!(task.reason.as_str(), "PROCESS_RESULT" | "HEARTBEAT")
                        });
                    (state.attached(), automatic)
                };
                let automatic_peer = automatic
                    .then(|| {
                        peers
                            .iter()
                            .find(|peer| peer.interactions.get())
                            .map(|peer| peer.id)
                    })
                    .flatten();
                for peer in peers {
                    let automatic = automatic_peer == Some(peer.id);
                    peer.run_started(&self.session_id, &run, automatic).await;
                }
                Vec::new()
            }
            SessionEvent::RunEnded {
                run,
                outcome,
                boundary,
                error,
                ..
            } => {
                self.record(
                    "run_ended",
                    json!({"run_id": run.run_id, "outcome": outcome, "boundary": boundary,
                        "error": error.as_ref().map(|error| error.code)}),
                );
                let mut state = self.state.borrow_mut();
                state.run = None;
                state.question = None;
                state.failure = error.map(|error| error.message);
                state.view.run_ended()
            }
            SessionEvent::Task(task) => {
                self.record(
                    "task",
                    json!({"task_id": task.task_id, "status": task.status, "reason": task.reason}),
                );
                if task.status.is_terminal() {
                    self.assembler.team.disband();
                }
                let mut state = self.state.borrow_mut();
                let paused = task.status == TaskStatus::PausedDecision;
                let notice =
                    paused.then(|| format!("任务已暂停（{}）。发送新消息可以继续。", task.reason));
                state.task = Some(task);
                notice.map_or_else(Vec::new, |text| vec![state.view.notice(&text)])
            }
            SessionEvent::Compaction(compaction) => {
                let mut detail = json!(compaction);
                detail["revision"] = json!(self.state.borrow().revision + 1);
                let mut diagnostic = detail.clone();
                diagnostic["model"] = json!(model_id(&self.state.borrow().choice));
                diagnostic["promptVersion"] = json!(mindcode_provider::SUMMARY_PROMPT_VERSION);
                self.record("compaction", diagnostic);
                let peers = {
                    let mut state = self.state.borrow_mut();
                    state.compaction = Some(compaction);
                    state.attached()
                };
                let notice = ext::CompactionNotice {
                    session_id: self.session_id.clone(),
                    status: detail,
                };
                for peer in peers {
                    let _ = peer
                        .conn()
                        .ext_notification(acp::ExtNotification::new(ext::COMPACTION, raw(&notice)))
                        .await;
                }
                Vec::new()
            }
            SessionEvent::ContextUsage(usage) => {
                let update = acp::UsageUpdate::new(usage.used, usage.size);
                self.state.borrow_mut().context_usage = usage;
                vec![Out {
                    audience: Audience::All,
                    update: acp::SessionUpdate::UsageUpdate(update),
                }]
            }
            SessionEvent::Notice(notice) => {
                self.state.borrow_mut().view.remember_notice(notice);
                Vec::new()
            }
            SessionEvent::SaveFailed(reason) => {
                self.record("save_failed", json!({"reason": reason}));
                Vec::new()
            }
        };
        self.send(outs).await;
        self.state.borrow_mut().revision += 1;
        self.changed.send_replace(());
    }

    /// Shows a pending permission prompt to a client that is not looking at
    /// it. Only a choice counts as an answer.
    fn ask_permission(self: &Rc<Self>, peer: &Rc<Peer>, id: &str) {
        let (request, answers) = {
            let mut state = self.state.borrow_mut();
            let Some(pending) = state.approvals.get_mut(id) else {
                return;
            };
            if !pending.asking.insert(peer.id) {
                return;
            }
            (pending.request.clone(), pending.answers.clone())
        };
        let (hub, peer, id) = (self.clone(), peer.clone(), id.to_string());
        spawn_local(async move {
            let outcome = tokio::select! {
                biased;
                outcome = peer.conn().request_permission(request) => outcome,
                // Decided by another client, timed out or withdrawn. ACP
                // cannot take a request back, so the client is told; the
                // request went out first.
                _ = answers.closed() => {
                    peer.permission_closed(&hub.session_id, &id).await;
                    return;
                }
            };
            if let Ok(acp::RequestPermissionOutcome::Selected(choice)) =
                outcome.map(|response| response.outcome)
            {
                let _ = match choice.option_id.0.as_ref() {
                    approval::ALLOW => answers.send(true),
                    approval::REJECT => answers.send(false),
                    _ => Ok(()),
                };
            } else if let Some(pending) = hub.state.borrow_mut().approvals.get_mut(&id) {
                // The client may be asked again when it takes the task over.
                pending.asking.remove(&peer.id);
            }
        });
    }

    /// Puts a permission prompt to the clients and waits for the first of
    /// them to decide.
    async fn approve(self: Rc<Self>, mut ask: Ask) {
        // The prompt follows the tool call it is about. Clients are not
        // shown the tool calls of child agents.
        let shown = ask.request.context.agent_id == team::ROOT;
        let mut changes = self.changed.subscribe();
        while shown && !self.state.borrow().view.shows(&ask.request.action.id) {
            tokio::select! {
                _ = ask.reply.closed() => return,
                changed = changes.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
        let id = ask.request.request_id.clone();
        let request = approval::prompt(&self.session_id, &ask.request);
        let (answers, mut answered) = mpsc::unbounded_channel();
        let peers = {
            let mut state = self.state.borrow_mut();
            let pending = Pending {
                request,
                answers,
                asking: BTreeSet::new(),
            };
            state.approvals.insert(id.clone(), pending);
            state.attached()
        };
        for peer in peers {
            self.ask_permission(&peer, &id);
        }
        let allowed = tokio::select! {
            // The Run gave up: it timed out or was cancelled.
            _ = ask.reply.closed() => None,
            answer = answered.recv() => answer,
        };
        self.state.borrow_mut().approvals.remove(&id);
        self.record(
            "permission",
            json!({"agent": ask.request.context.agent_id, "action": ask.request.action.name,
                "risk": ask.request.risk, "allowed": allowed}),
        );
        if let Some(allowed) = allowed {
            let _ = ask.reply.send(allowed);
        }
    }

    fn options(&self) -> Vec<acp::SessionConfigOption> {
        let state = self.state.borrow();
        let models: Vec<_> = self
            .config
            .borrow()
            .catalog()
            .into_iter()
            .map(|(provider, model)| {
                let name = if model.name.is_empty() {
                    &model.id
                } else {
                    &model.name
                };
                acp::SessionConfigSelectOption::new(format!("{provider}/{}", model.id), name)
                    .description(provider.to_string())
                    .meta(meta(json!({"provider": provider, "model": model.id})))
            })
            .collect();
        // A read-only session stays read-only.
        let modes = match state.approval {
            Approval::ReadOnly => vec![(Approval::ReadOnly, "只读")],
            _ => vec![
                (Approval::AskUser, "逐次审批"),
                (Approval::FullAccept, "自动允许"),
                (Approval::ReadOnly, "只读"),
            ],
        };
        let modes: Vec<_> = modes
            .into_iter()
            .map(|(mode, name)| acp::SessionConfigSelectOption::new(mode.as_str(), name))
            .collect();
        vec![
            acp::SessionConfigOption::select(
                "heartbeat",
                "Heartbeat",
                if self.assembler.heartbeat.status().enabled {
                    "on"
                } else {
                    "off"
                },
                vec![
                    acp::SessionConfigSelectOption::new("off", "Off"),
                    acp::SessionConfigSelectOption::new("on", "On"),
                ],
            ),
            acp::SessionConfigOption::select("model", "模型", model_id(&state.choice), models),
            acp::SessionConfigOption::select("permissions", "权限", state.approval.as_str(), modes),
        ]
    }

    fn described(&self) -> acp::Meta {
        let state = self.state.borrow();
        let compaction = state.compaction.as_ref().map(|status| {
            let mut status = json!(status);
            status["revision"] = json!(state.revision);
            status
        });
        meta(json!({
            "model": state.choice.model.id,
            "compaction": 1,
            "heartbeat": 1,
            "compactionStatus": compaction,
        }))
    }

    fn usage(&self) -> acp::SessionUpdate {
        let state = self.state.borrow();
        acp::SessionUpdate::UsageUpdate(acp::UsageUpdate::new(
            state.context_usage.used,
            state.context_usage.size,
        ))
    }

    fn status(&self) -> ext::Status {
        let state = self.state.borrow();
        ext::Status {
            session_id: self.session_id.clone(),
            workspace: self.root.display().to_string(),
            model: model_id(&state.choice),
            permissions: state.approval.as_str().to_string(),
            task: state.task.as_ref().map(|task| ext::TaskState {
                task_id: task.task_id.clone(),
                status: json!(task.status).as_str().unwrap_or_default().to_string(),
                reason: task.reason.clone(),
                run_number: state.run.as_ref().map(|run| run.run_number),
            }),
            clients: state.peers.len(),
            compaction: state.compaction.as_ref().map(|status| {
                let mut status = json!(status);
                status["revision"] = json!(state.revision);
                status
            }),
        }
    }

    async fn catch_up(&self) -> acp::Result<()> {
        let mut changes = self.changed.subscribe();
        let barrier = self.session.snapshot().await.map_err(rejected)?.revision;
        while self.state.borrow().revision < barrier {
            changes
                .changed()
                .await
                .map_err(|_| failed("the session is closed"))?;
        }
        Ok(())
    }

    fn check(&self, session_id: &acp::SessionId) -> acp::Result<()> {
        if session_id.0.as_ref() == self.session_id {
            Ok(())
        } else {
            Err(refused(format!("this is session {}", self.session_id)))
        }
    }

    fn accepting(&self) -> acp::Result<()> {
        if self.state.borrow().stopping {
            Err(refused("the session is stopping"))
        } else {
            Ok(())
        }
    }

    fn check_workspace(&self, cwd: &std::path::Path) -> acp::Result<()> {
        match cwd.canonicalize() {
            Ok(cwd) if cwd == self.root => Ok(()),
            _ => Err(refused(format!(
                "the session belongs to workspace {}",
                self.root.display()
            ))),
        }
    }

    /// What the driving client should do given everything applied so far.
    fn step(&self, peer: &Peer) -> Step {
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        if state.driver != Some(peer.id) {
            return Step::Done(Err(failed("the client is gone")));
        }
        let Some(task) = &state.task else {
            return Step::Wait;
        };
        let done = |reason| Step::Done(Ok(reason));
        match task.status {
            TaskStatus::Completed => done(acp::StopReason::EndTurn),
            TaskStatus::Cancelled | TaskStatus::Abandoned => done(acp::StopReason::Cancelled),
            TaskStatus::PausedDecision => done(acp::StopReason::MaxTurnRequests),
            TaskStatus::FailedRuntime => {
                let reason = state.failure.clone().unwrap_or_else(|| task.reason.clone());
                Step::Done(Err(failed(reason)))
            }
            TaskStatus::Running => Step::Wait,
            TaskStatus::WaitingInput => {
                let (Some(question), Some(run)) = (&state.question, &state.run) else {
                    return Step::Wait;
                };
                if state.asked.as_ref() == Some(&question.prompt_id) {
                    return Step::Wait;
                }
                // Without the extension the question ends the turn and the
                // next prompt answers it.
                if !peer.interactions.get() {
                    return done(acp::StopReason::EndTurn);
                }
                state.asked = Some(question.prompt_id.clone());
                let (text, options) = if peer.question_options.get() {
                    (question.text.clone(), question.options.clone())
                } else {
                    (
                        format_question(&question.text, &question.options),
                        Vec::new(),
                    )
                };
                Step::Ask(ext::AskUser {
                    session_id: self.session_id.clone(),
                    task_id: run.task_id.clone(),
                    run_number: run.run_number,
                    request_id: question.prompt_id.clone(),
                    question: text,
                    options,
                })
            }
        }
    }

    fn ask(self: &Rc<Self>, peer: &Rc<Peer>, ask: ext::AskUser) {
        let (hub, peer) = (self.clone(), peer.clone());
        spawn_local(async move {
            let request = acp::ExtRequest::new(ext::ASK_USER, raw(&ask));
            // A client that declines or disappears leaves the question open.
            let Ok(response) = peer.conn().ext_method(request).await else {
                return;
            };
            if let Ok(ext::AskUserReply {
                answer: Some(answer),
                ..
            }) = parse(&response.0)
            {
                let _ = hub.session.answer(&ask.request_id, answer).await;
            }
        });
    }

    /// Follows the task for the client that prompted until its turn is over.
    async fn settle(
        self: &Rc<Self>,
        peer: &Rc<Peer>,
        barrier: u64,
    ) -> acp::Result<acp::StopReason> {
        let mut changes = self.changed.subscribe();
        let mut greeted = false;
        loop {
            if self.state.borrow().revision >= barrier {
                if !greeted {
                    greeted = true;
                    self.greet(peer).await;
                }
                match self.step(peer) {
                    Step::Done(result) => return result,
                    Step::Ask(ask) => self.ask(peer, ask),
                    Step::Wait => {}
                }
            } else if self.state.borrow().driver != Some(peer.id) {
                return Err(failed("the client is gone"));
            }
            if changes.changed().await.is_err() {
                return Err(failed("the session is closed"));
            }
        }
    }

    /// Brings a client that takes over a task in progress up to date.
    async fn greet(self: &Rc<Self>, peer: &Rc<Peer>) {
        let (run, approvals) = {
            let mut state = self.state.borrow_mut();
            let approvals: Vec<_> = state.approvals.keys().cloned().collect();
            let run = state.run.clone();
            let run = run.filter(|run| state.announced.as_ref() != Some(&run.run_id));
            if let Some(run) = &run {
                state.announced = Some(run.run_id.clone());
            }
            (run, approvals)
        };
        if let Some(run) = run {
            peer.run_started(&self.session_id, &run, false).await;
        }
        for id in approvals {
            self.ask_permission(peer, &id);
        }
    }

    /// A prompt starts a task, or continues the one that is not finished:
    /// it resumes a paused task, answers a pending question and steers a
    /// running task.
    async fn prompt(
        self: &Rc<Self>,
        peer: &Rc<Peer>,
        text: Option<String>,
    ) -> acp::Result<acp::StopReason> {
        self.accepting()?;
        if !peer.attached.get() {
            return Err(refused("the session has not been opened"));
        }
        {
            let mut state = self.state.borrow_mut();
            if state.compaction_requested && text.is_some() {
                return Err(refused("the session is compacting context"));
            }
            if state.driver.is_some() {
                return Err(refused("another prompt is being answered"));
            }
            state.driver = Some(peer.id);
        }
        let _turn = Turn {
            hub: self,
            peer: peer.id,
        };
        let snapshot = self.session.snapshot().await.map_err(rejected)?;
        self.accepting()?;
        let Some(text) = text else {
            if snapshot.task.is_none() {
                return Err(refused("the session has no task to follow"));
            }
            return self.settle(peer, snapshot.revision).await;
        };
        if snapshot.compacting {
            return Err(refused("the session is compacting context"));
        }
        let unfinished = snapshot.task.filter(|task| !task.status.is_terminal());
        let started = match unfinished.map(|task| task.status) {
            None => {
                let assembler = &self.assembler;
                let request = TaskRequest {
                    text,
                    criteria: Vec::new(),
                    budget: assemble::budget(&assembler.settings, assembler.profile),
                };
                let team = assembler.team.clone();
                self.session
                    .submit_with(request, move || team.renew())
                    .await
                    .map(drop)
            }
            Some(TaskStatus::PausedDecision) => {
                self.assembler.team.renew();
                self.session.resume(Some(text), None).await.map(drop)
            }
            Some(TaskStatus::WaitingInput) => match snapshot.question {
                Some(question) => {
                    let answered = self.session.answer(&question.prompt_id, text).await;
                    // The task goes on; the question must not end this turn.
                    self.state.borrow_mut().asked = Some(question.prompt_id);
                    answered
                }
                None => Err(SessionError::Rejected("the task is busy".into())),
            },
            Some(_) => match snapshot.run {
                Some(run) => {
                    let steered = self.session.steer(&run.task_id, run.run_number, text).await;
                    // The agent may be waiting for its children.
                    self.assembler.team.nudge();
                    steered
                }
                None => Err(SessionError::Rejected("the task is between runs".into())),
            },
        };
        if started.is_err() {
            self.catch_up().await?;
        }
        started.map_err(rejected)?;
        let barrier = self.session.snapshot().await.map_err(rejected)?.revision;
        self.settle(peer, barrier).await
    }

    async fn configure(
        &self,
        peer: &Peer,
        option: &str,
        value: &str,
        credential_id: Option<&str>,
    ) -> acp::Result<()> {
        self.accepting()?;
        if option == "heartbeat" {
            let enabled = match value {
                "on" => true,
                "off" => false,
                _ => return Err(refused("heartbeat must be on or off")),
            };
            self.assembler
                .heartbeat
                .enable(enabled, crate::heartbeat::now())
                .map_err(failed)?;
            self.changed.send_replace(());
            return Ok(());
        }
        let mut updated_config = None;
        let (mut choice, mut approval) = {
            let state = self.state.borrow();
            if state.compaction_requested {
                return Err(refused("the session is compacting context"));
            }
            (state.choice.clone(), state.approval)
        };
        match option {
            "model" => {
                let Some((provider, model)) = value.split_once('/') else {
                    return Err(refused("a model is named provider/model"));
                };
                let config = Config::load(self.config.borrow().directory()).map_err(refused)?;
                let selected = config
                    .resolve(Some(provider), Some(model))
                    .map_err(refused)?;
                if credential_id.is_some_and(|expected| selected.credential.identity() != expected)
                {
                    return Err(refused(
                        "The login changed; reload the model list before selecting a model",
                    ));
                }
                if credential_id.is_none()
                    && selected.provider == choice.provider
                    && selected.credential.identity() != choice.credential.identity()
                {
                    return Err(refused(
                        "The saved login changed; use /login in this session to switch accounts",
                    ));
                }
                choice = selected;
                updated_config = Some(config);
            }
            "permissions" => {
                let mode = Approval::parse(value).map_err(refused)?;
                if approval == Approval::ReadOnly && mode != approval {
                    return Err(refused("a read-only session stays read-only"));
                }
                approval = mode;
            }
            other => return Err(refused(format!("unknown option {other}"))),
        }
        let engine = self.assembler.engine(&choice, approval).map_err(failed)?;
        self.session
            .replace_engine(engine)
            .await
            .map_err(rejected)?;
        if let Some(config) = updated_config {
            *self.config.borrow_mut() = config;
        }
        self.record(
            "configured",
            json!({"model": model_id(&choice), "permissions": approval.as_str()}),
        );
        let others: Vec<_> = {
            let mut state = self.state.borrow_mut();
            state.choice = choice;
            state.approval = approval;
            state.attached()
        };
        let update = acp::ConfigOptionUpdate::new(self.options());
        for other in others.iter().filter(|other| other.id != peer.id) {
            let update = acp::SessionUpdate::ConfigOptionUpdate(update.clone());
            other.update(&self.session_id, update).await;
        }
        Ok(())
    }

    /// How long to stay without clients, or `None` while there is work.
    fn grace(&self, vacant: Duration) -> Option<Duration> {
        let state = self.state.borrow();
        if state.stopping
            || self.assembler.heartbeat.status().enabled
            || !state.peers.is_empty()
            || state.compaction_requested
            || state
                .compaction
                .as_ref()
                .is_some_and(|c| c.state == CompactionState::Started)
        {
            return None;
        }
        if self
            .assembler
            .exec
            .has_running(&format!("{}\u{1f}{}", team::ROOT, self.session_id))
        {
            return None;
        }
        match state.task.as_ref().map(|task| task.status) {
            Some(TaskStatus::Running | TaskStatus::WaitingInput | TaskStatus::PausedDecision) => {
                None
            }
            _ => Some(vacant),
        }
    }

    /// Resolves once nobody has needed the session for long enough.
    pub async fn vacated(&self, vacant: Duration) {
        let mut changes = self.changed.subscribe();
        loop {
            match self.grace(vacant) {
                None => {
                    if changes.changed().await.is_err() {
                        return;
                    }
                }
                Some(grace) => tokio::select! {
                    _ = tokio::time::sleep(grace) => return,
                    _ = changes.changed() => {}
                },
            }
        }
    }

    /// The maintenance client uses a one-shot connection and closes it after
    /// receiving its acknowledgement. Waiting for that disconnect keeps the
    /// ACP writer alive until the stop response has reached the client.
    pub async fn stopped(&self) {
        let mut changes = self.changed.subscribe();
        loop {
            {
                let state = self.state.borrow();
                if state.stop_complete
                    && state
                        .stop_peer
                        .is_some_and(|id| !state.peers.contains_key(&id))
                {
                    return;
                }
            }
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    async fn stop(&self, peer: u64) -> acp::Result<()> {
        {
            let mut state = self.state.borrow_mut();
            if state.stop_peer.is_some() {
                return Err(refused("the session is already stopping"));
            }
            state.stopping = true;
            state.stop_peer = Some(peer);
        }
        self.changed.send_replace(());
        let result = async {
            let disabled = self.assembler.heartbeat.stop();
            let shutdown = self.shut_down().await;
            let finished = self
                .assembler
                .heartbeat
                .finish("cancelled", crate::heartbeat::now());
            disabled.map_err(failed)?;
            shutdown.map_err(failed)?;
            finished.map_err(failed)
        }
        .await;
        let mut state = self.state.borrow_mut();
        if result.is_ok() {
            state.stop_complete = true;
        } else {
            // A failed durable write may be retried without admitting new work.
            state.stop_peer = None;
        }
        drop(state);
        self.changed.send_replace(());
        result
    }

    /// Stops the task, saves the conversation and waits for managed commands.
    pub async fn shut_down(&self) -> Result<(), String> {
        if self.state.borrow().shutdown_done {
            return Ok(());
        }
        let saved = if self.state.borrow().conversation_closed {
            Ok(())
        } else {
            self.session.close_checked().await
        };
        if saved.is_ok() {
            self.state.borrow_mut().conversation_closed = true;
        }
        self.assembler.team.close().await;
        let processes = self.assembler.exec.close_and_wait().await;
        saved.map_err(|error| format!("cannot save conversation: {error}"))?;
        processes?;
        self.record("owner_stopped", json!({}));
        self.state.borrow_mut().shutdown_done = true;
        Ok(())
    }
}

fn login_selection(meta: Option<&acp::Meta>) -> acp::Result<Option<ext::LoginSelection>> {
    meta.and_then(|meta| meta.get("mindcode"))
        .and_then(|meta| meta.get("login"))
        .map(|value| {
            serde_json::from_value(value.clone()).map_err(|_| refused("invalid login selection"))
        })
        .transpose()
}

fn model_id(choice: &ModelChoice) -> String {
    format!("{}/{}", choice.provider, choice.model.id)
}

fn prompt_text(blocks: &[acp::ContentBlock]) -> acp::Result<String> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            acp::ContentBlock::Text(text) => parts.push(text.text.as_str()),
            acp::ContentBlock::ResourceLink(link) => parts.push(link.uri.as_str()),
            _ => return Err(refused("only text prompts are supported")),
        }
    }
    let text = parts.join("\n");
    if text.trim().is_empty() {
        return Err(refused("the prompt is empty"));
    }
    Ok(text)
}

struct Handler {
    hub: Rc<Hub>,
    peer: Rc<Peer>,
}

#[async_trait::async_trait(?Send)]
impl acp::Agent for Handler {
    async fn initialize(
        &self,
        args: acp::InitializeRequest,
    ) -> acp::Result<acp::InitializeResponse> {
        self.peer
            .interactions
            .set(ext::interactions(args.meta.as_ref()));
        self.peer
            .question_options
            .set(ext::question_options(args.meta.as_ref()));
        serde_json::from_value(ext::initialize_result()).map_err(failed)
    }

    async fn authenticate(
        &self,
        _: acp::AuthenticateRequest,
    ) -> acp::Result<acp::AuthenticateResponse> {
        Ok(acp::AuthenticateResponse::default())
    }

    async fn new_session(
        &self,
        args: acp::NewSessionRequest,
    ) -> acp::Result<acp::NewSessionResponse> {
        self.hub.check_workspace(&args.cwd)?;
        self.hub.catch_up().await?;
        if let Some(selection) = login_selection(args.meta.as_ref())? {
            self.hub
                .configure(
                    &self.peer,
                    "model",
                    &format!("{}/{}", selection.provider, selection.model),
                    Some(&selection.credential_id),
                )
                .await?;
        }
        self.peer.attached.set(true);
        self.peer
            .update(&self.hub.session_id, self.hub.usage())
            .await;
        Ok(acp::NewSessionResponse::new(self.hub.session_id.clone())
            .config_options(self.hub.options())
            .meta(self.hub.described()))
    }

    async fn load_session(
        &self,
        args: acp::LoadSessionRequest,
    ) -> acp::Result<acp::LoadSessionResponse> {
        self.hub.check(&args.session_id)?;
        self.hub.check_workspace(&args.cwd)?;
        self.hub.catch_up().await?;
        if let Some(selection) = login_selection(args.meta.as_ref())? {
            self.hub
                .configure(
                    &self.peer,
                    "model",
                    &format!("{}/{}", selection.provider, selection.model),
                    Some(&selection.credential_id),
                )
                .await?;
        }
        // History and attachment happen in one go, so that the client sees
        // every update exactly once.
        let history = self.hub.state.borrow().view.replay();
        self.peer.attached.set(true);
        for update in history {
            self.peer.update(&self.hub.session_id, update).await;
        }
        self.peer
            .update(&self.hub.session_id, self.hub.usage())
            .await;
        Ok(acp::LoadSessionResponse::new()
            .config_options(self.hub.options())
            .meta(self.hub.described()))
    }

    async fn list_sessions(
        &self,
        args: acp::ListSessionsRequest,
    ) -> acp::Result<acp::ListSessionsResponse> {
        crate::list_sessions(self.hub.history_dir.clone(), args).await
    }

    async fn prompt(&self, args: acp::PromptRequest) -> acp::Result<acp::PromptResponse> {
        self.hub.check(&args.session_id)?;
        let text = prompt_text(&args.prompt)?;
        let reason = self.hub.prompt(&self.peer, Some(text)).await?;
        Ok(acp::PromptResponse::new(reason))
    }

    async fn cancel(&self, args: acp::CancelNotification) -> acp::Result<()> {
        self.hub.check(&args.session_id)?;
        // Nothing to cancel is fine.
        let _ = self.hub.session.cancel().await;
        Ok(())
    }

    async fn set_session_config_option(
        &self,
        args: acp::SetSessionConfigOptionRequest,
    ) -> acp::Result<acp::SetSessionConfigOptionResponse> {
        self.hub.check(&args.session_id)?;
        let selection = login_selection(args.meta.as_ref())?;
        if let Some(selection) = &selection {
            if args.config_id.0.as_ref() != "model"
                || args.value.0.as_ref() != format!("{}/{}", selection.provider, selection.model)
            {
                return Err(refused(
                    "The login selection does not match the requested model",
                ));
            }
        }
        self.hub
            .configure(
                &self.peer,
                args.config_id.0.as_ref(),
                args.value.0.as_ref(),
                selection
                    .as_ref()
                    .map(|selection| selection.credential_id.as_str()),
            )
            .await?;
        Ok(acp::SetSessionConfigOptionResponse::new(self.hub.options()))
    }

    async fn ext_method(&self, args: acp::ExtRequest) -> acp::Result<acp::ExtResponse> {
        match args.method.as_ref() {
            ext::SESSION_STOP => {
                let request: ext::SessionStop = parse(&args.params)?;
                self.hub.check(&request.session_id.into())?;
                self.hub.stop(self.peer.id).await?;
                Ok(acp::ExtResponse::new(raw(&json!({"stopped": true}))))
            }
            ext::HEARTBEAT => {
                let request: ext::HeartbeatRequest = parse(&args.params)?;
                self.hub.check(&request.session_id.into())?;
                if !self.peer.attached.get() {
                    return Err(refused("the session has not been opened"));
                }
                if let Some(enabled) = request.enabled {
                    self.hub.accepting()?;
                    self.hub
                        .assembler
                        .heartbeat
                        .enable(enabled, crate::heartbeat::now())
                        .map_err(failed)?;
                    self.hub.changed.send_replace(());
                }
                Ok(acp::ExtResponse::new(raw(&self
                    .hub
                    .assembler
                    .heartbeat
                    .status())))
            }
            ext::COMPACT => {
                let request: ext::Compact = parse(&args.params)?;
                self.hub.check(&request.session_id.into())?;
                self.hub.accepting()?;
                if !self.peer.attached.get() {
                    return Err(refused("the session has not been opened"));
                }
                {
                    let mut state = self.hub.state.borrow_mut();
                    if state.driver.is_some() || state.compaction_requested {
                        return Err(refused("the session is busy"));
                    }
                    state.compaction_requested = true;
                }
                let _request = CompactRequest(&self.hub);
                let result = self.hub.session.compact().await;
                self.hub.catch_up().await?;
                Ok(acp::ExtResponse::new(raw(&result.map_err(rejected)?)))
            }
            ext::STEER => {
                let steer: ext::Steer = parse(&args.params)?;
                if steer.session_id != self.hub.session_id {
                    return Err(refused(format!("this is session {}", self.hub.session_id)));
                }
                self.hub.accepting()?;
                self.hub
                    .session
                    .steer_input(&steer.task_id, steer.run_number, steer.text, steer.input_id)
                    .await
                    .map_err(rejected)?;
                self.hub.assembler.team.nudge();
                Ok(acp::ExtResponse::new(raw(&ext::SteerReply {
                    queued: true,
                })))
            }
            ext::FOLLOW => {
                let request: ext::Follow = parse(&args.params)?;
                self.hub.check(&request.session_id.into())?;
                let reason = self.hub.prompt(&self.peer, None).await?;
                Ok(acp::ExtResponse::new(raw(&acp::PromptResponse::new(
                    reason,
                ))))
            }
            ext::STATUS => {
                self.hub.catch_up().await?;
                Ok(acp::ExtResponse::new(raw(&self.hub.status())))
            }
            _ => Err(acp::Error::method_not_found()),
        }
    }
}

/// Serves one client until it disconnects. The task it started goes on.
pub(crate) async fn connection(hub: Rc<Hub>, stream: UnixStream) {
    let (read, write) = stream.into_split();
    let id = {
        let mut state = hub.state.borrow_mut();
        state.next_peer += 1;
        state.next_peer
    };
    let peer = Rc::new(Peer {
        id,
        conn: OnceCell::new(),
        interactions: Cell::new(false),
        question_options: Cell::new(false),
        attached: Cell::new(false),
    });
    let handler = Handler {
        hub: hub.clone(),
        peer: peer.clone(),
    };
    let (conn, io) =
        acp::AgentSideConnection::new(handler, write.compat_write(), read.compat(), |future| {
            spawn_local(future);
        });
    let _ = peer.conn.set(conn);
    hub.state.borrow_mut().peers.insert(id, peer);
    hub.changed.send_replace(());
    let _ = io.await;
    hub.state.borrow_mut().peers.remove(&id);
    hub.release(id);
}

/// Applies the session's events in order for as long as it lives.
pub(crate) async fn pump(hub: Rc<Hub>, mut events: mpsc::UnboundedReceiver<SessionEvent>) {
    while let Some(event) = events.recv().await {
        hub.apply(event).await;
    }
}

/// Process output has no model round trip: it updates the original tool call.
pub(crate) async fn processes(
    hub: Rc<Hub>,
    mut events: mpsc::Receiver<mindcode_tools::ProcessUpdate>,
) {
    while let Some(update) = events.recv().await {
        let source = &update.source;
        if source.context.agent_id == team::ROOT {
            let mut changes = hub.changed.subscribe();
            while !hub.state.borrow().view.process_started(&source.action.id) {
                if changes.changed().await.is_err() {
                    return;
                }
            }
            let outs = hub.state.borrow_mut().view.process(&update);
            hub.send(outs).await;
        }
        if update.finished && update.detached {
            let process_id = update.result["session_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let body = json!({"action_id":source.action.id,"run_id":source.context.run_id,
                "task_id":source.context.task_id,
                "result":update.result})
            .to_string();
            let recipient = if source.context.agent_id == team::ROOT {
                Some(hub.session.clone())
            } else {
                hub.assembler.team.child(&source.context.agent_id).ok()
            };
            if let Some(recipient) = recipient {
                let _ = recipient.notify_process(process_id, body).await;
            }
        }
        hub.changed.send_replace(());
    }
}

/// Starts a prompt for every permission a Run asks for.
pub(crate) async fn approvals(hub: Rc<Hub>, mut asks: mpsc::UnboundedReceiver<Ask>) {
    while let Some(ask) = asks.recv().await {
        spawn_local(hub.clone().approve(ask));
    }
}

/// The owner, not a client or a previous Run, owns this future.
pub(crate) async fn heartbeat(hub: Rc<Hub>) {
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if hub.state.borrow().stopping {
            continue;
        }
        let heartbeat = &hub.assembler.heartbeat;
        let status = heartbeat.status();
        if !status.enabled
            || !status
                .next_wake_at
                .is_some_and(|at| at <= crate::heartbeat::now())
        {
            continue;
        }
        let Ok(snapshot) = hub.session.snapshot().await else {
            if hub.state.borrow().stopping {
                continue;
            }
            return;
        };
        if snapshot.compacting
            || snapshot
                .task
                .as_ref()
                .is_some_and(|task| !task.status.is_terminal())
        {
            continue;
        }
        {
            let state = hub.state.borrow();
            if state.stopping || state.driver.is_some() || state.compaction_requested {
                continue;
            }
        }
        // Subscribe before submission: even a fast task's terminal event must not
        // be lost when a user submits the next task before a timer tick.
        let Ok((_, mut events)) = hub.session.attach().await else {
            if hub.state.borrow().stopping {
                continue;
            }
            return;
        };
        let reason = match heartbeat.begin(crate::heartbeat::now()) {
            Ok(Some(reason)) => reason,
            Ok(None) => continue,
            Err(error) => {
                hub.record("heartbeat_error", json!({"error": error}));
                continue;
            }
        };
        let team = hub.assembler.team.clone();
        let event = Wakeup::Timer {
            scheduled_at: status.next_wake_at.expect("due timer"),
            reason: reason.clone(),
        };
        let mut outcome = "failed";
        match hub
            .session
            .wake(
                event,
                assemble::budget(&hub.assembler.settings, hub.assembler.profile),
                move || team.renew(),
            )
            .await
        {
            Ok(task) => {
                hub.record(
                    "heartbeat_started",
                    json!({"task_id": task.task_id, "reason": reason}),
                );
                while let Some(event) = events.recv().await {
                    if let SessionEvent::Task(ended) = event {
                        if ended.task_id == task.task_id && ended.status.is_terminal() {
                            outcome = match ended.status {
                                TaskStatus::Completed => "completed",
                                TaskStatus::Cancelled => "cancelled",
                                _ => "failed",
                            };
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                hub.record("heartbeat_error", json!({"error": format!("{error:?}")}));
            }
        }
        let finished_at = crate::heartbeat::now();
        while let Err(error) = heartbeat.finish(outcome, finished_at) {
            hub.record("heartbeat_error", json!({"error": error}));
            // Retry saving the outcome, never the Agent invocation.
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        hub.record("heartbeat_finished", json!({"outcome": outcome}));
        hub.changed.send_replace(());
    }
}
