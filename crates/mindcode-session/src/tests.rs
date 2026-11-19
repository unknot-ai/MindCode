//! Sessions driven end to end: a scripted model behind the real provider
//! adapter, and the real tools working in a temporary workspace.

use crate::testing::TempDir;
use crate::*;
use async_trait::async_trait;
use mindcode_core::{
    AcceptanceCriterion, AgentError, ControlKind, ErrorCode, Message, Role, Summarizer,
    SummaryResult, SummaryStrategy, TaskBudgetLimits, TaskSnapshot, TaskStatus, ToolCall, Usage,
};
use mindcode_provider::{
    ModelRequest, ModelResponse, Provider, ProviderError, ProviderReasoner, TextSink,
};
use mindcode_runtime::{
    ApprovalMode, ContextUpdates, PermissionConfig, PermissionController, RunConfig, Runtime,
};
use mindcode_tools::{
    builtin_tools, ExecConfig, ExecManager, ToolExecutor, ToolRegistry, Workspace,
};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};

enum Turn {
    Text(&'static str),
    Call(&'static str, Value),
    Hang,
    Panic,
    NetworkError,
}

/// Answers the n-th request with whatever the script says.
struct Model {
    script: Box<dyn Fn(usize) -> Turn + Send + Sync>,
    requests: Mutex<Vec<Vec<Message>>>,
    offered_tools: Mutex<Vec<Vec<String>>>,
    /// Every request waits for a permit when set.
    gate: Option<Arc<Semaphore>>,
    usage: Usage,
}

impl Model {
    fn new(script: impl Fn(usize) -> Turn + Send + Sync + 'static) -> Self {
        Self {
            script: Box::new(script),
            requests: Mutex::default(),
            offered_tools: Mutex::default(),
            gate: None,
            usage: Usage::default(),
        }
    }

    fn request(&self, index: usize) -> Vec<Message> {
        self.requests.lock().unwrap()[index].clone()
    }

    fn offers_silent_completion(&self, index: usize) -> bool {
        self.offered_tools.lock().unwrap()[index]
            .iter()
            .any(|name| name == "complete_silently")
    }
}

#[async_trait]
impl Provider for Model {
    async fn complete(
        &self,
        request: ModelRequest<'_>,
        _: TextSink<'_>,
    ) -> Result<ModelResponse, ProviderError> {
        let index = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request.messages.to_vec());
            requests.len() - 1
        };
        self.offered_tools
            .lock()
            .unwrap()
            .push(request.tools.iter().map(|tool| tool.name.clone()).collect());
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        let mut response = ModelResponse {
            usage: self.usage,
            ..ModelResponse::default()
        };
        match (self.script)(index) {
            Turn::Text(text) => response.content = text.into(),
            Turn::Call(name, arguments) => response.tool_calls.push(ToolCall {
                id: format!("call{index}"),
                name: name.into(),
                arguments,
            }),
            Turn::Hang => std::future::pending().await,
            Turn::Panic => panic!("scripted model failure"),
            Turn::NetworkError => {
                let mut error = ProviderError::transport("network failed token=secret123");
                error.retryable = false;
                return Err(error);
            }
        }
        Ok(response)
    }
}

struct FixedSummary {
    reply: Result<String, AgentError>,
    calls: AtomicUsize,
    requests: Mutex<Vec<(Vec<Message>, u64, SummaryStrategy)>>,
}

impl FixedSummary {
    fn compaction(reply: Result<&str, &str>, max_tokens: u64) -> (Arc<Self>, Compaction) {
        let summarizer = Arc::new(Self {
            reply: reply
                .map(str::to_string)
                .map_err(|message| AgentError::new(ErrorCode::ProviderError, message)),
            calls: AtomicUsize::new(0),
            requests: Mutex::default(),
        });
        let compaction = Compaction {
            policy: ContextPolicy {
                max_tokens,
                ..ContextPolicy::default()
            },
            summarizer: summarizer.clone(),
        };
        (summarizer, compaction)
    }
}

#[async_trait]
impl Summarizer for FixedSummary {
    async fn summarize(
        &self,
        messages: &[Message],
        max_output_tokens: u64,
        strategy: SummaryStrategy,
    ) -> Result<SummaryResult, AgentError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.requests
            .lock()
            .unwrap()
            .push((messages.to_vec(), max_output_tokens, strategy));
        self.reply.clone().map(|content| SummaryResult {
            content: Ok(content),
            usage: Usage::default(),
        })
    }
}

struct HeldSummary {
    gate: Arc<Semaphore>,
    result: SummaryResult,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
}

struct SequenceSummary {
    results: Mutex<std::collections::VecDeque<Result<SummaryResult, AgentError>>>,
    requests: Mutex<Vec<(Vec<Message>, SummaryStrategy)>>,
    fallback_gate: Option<Arc<Semaphore>>,
}

#[async_trait]
impl Summarizer for SequenceSummary {
    async fn summarize(
        &self,
        messages: &[Message],
        _: u64,
        strategy: SummaryStrategy,
    ) -> Result<SummaryResult, AgentError> {
        self.requests
            .lock()
            .unwrap()
            .push((messages.to_vec(), strategy));
        if strategy == SummaryStrategy::Standalone {
            if let Some(gate) = &self.fallback_gate {
                gate.acquire().await.unwrap().forget();
            }
        }
        self.results
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected summary attempt")
    }
}

fn context_overflow() -> AgentError {
    AgentError::new(
        ErrorCode::ContextLengthExceeded,
        "provider context limit exceeded",
    )
    .with_reason("context_length_exceeded")
}

#[async_trait]
impl Summarizer for HeldSummary {
    async fn summarize(
        &self,
        messages: &[Message],
        _: u64,
        _: SummaryStrategy,
    ) -> Result<SummaryResult, AgentError> {
        self.requests.lock().unwrap().push(messages.to_vec());
        self.gate.acquire().await.unwrap().forget();
        Ok(self.result.clone())
    }
}

fn held_compaction(
    gate: Arc<Semaphore>,
    content: Result<&str, &str>,
    max_tokens: u64,
    usage: Usage,
) -> Compaction {
    Compaction {
        policy: ContextPolicy {
            max_tokens,
            ..ContextPolicy::default()
        },
        summarizer: Arc::new(HeldSummary {
            gate,
            requests: Arc::default(),
            result: SummaryResult {
                content: content
                    .map(str::to_string)
                    .map_err(|message| AgentError::new(ErrorCode::ProviderError, message)),
                usage,
            },
        }),
    }
}

fn engine(
    workspace: &Path,
    model: Arc<Model>,
    config: RunConfig,
    compaction: Option<Compaction>,
) -> Engine {
    let workspace = Workspace::new(workspace).unwrap();
    let exec = Arc::new(ExecManager::new(ExecConfig::default()));
    let mut registry = ToolRegistry::new();
    for tool in builtin_tools(&workspace, exec) {
        registry.register(tool).unwrap();
    }
    let reasoner = ProviderReasoner::new(model, "scripted", registry.specs()).unwrap();
    let permissions =
        PermissionController::new(PermissionConfig::new(ApprovalMode::FullAccept), None);
    let runtime = Runtime::new(
        config,
        Arc::new(reasoner),
        Arc::new(ToolExecutor::new(Arc::new(registry))),
        Arc::new(permissions),
    )
    .unwrap();
    Engine {
        runtime: Arc::new(runtime),
        system_prompt: "You are the test agent.".into(),
        compaction,
    }
}

fn with_updates(mut engine: Engine, updates: ContextUpdates) -> Engine {
    let runtime = Arc::try_unwrap(engine.runtime).ok().unwrap();
    engine.runtime = Arc::new(runtime.with_context_updates(updates));
    engine
}

fn disclosures(skills: &str) -> ContextUpdates {
    let current = [Message::control(ControlKind::Skills, skills)];
    Arc::new(move |messages| {
        current
            .iter()
            .filter(|update| {
                messages
                    .iter()
                    .rev()
                    .find(|message| message.control == update.control)
                    != Some(*update)
            })
            .cloned()
            .collect()
    })
}

fn disclosure_counts(messages: &[Message]) -> [usize; 2] {
    [ControlKind::Environment, ControlKind::Skills].map(|kind| {
        messages
            .iter()
            .filter(|message| message.control == Some(kind))
            .count()
    })
}

struct World {
    dir: TempDir,
    model: Arc<Model>,
    store: ConversationStore,
    session: Session,
    events: mpsc::UnboundedReceiver<SessionEvent>,
}

impl World {
    async fn start(model: Model, config: RunConfig, compaction: Option<Compaction>) -> Self {
        let dir = TempDir::new();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let model = Arc::new(model);
        let store = ConversationStore::new(dir.path().join("conversations"));
        let session = Session::spawn(
            Conversation::new("s1", &workspace),
            engine(&workspace, model.clone(), config, compaction),
            SessionConfig {
                agent_id: "main".into(),
                store: Some(store.clone()),
            },
        );
        let (_, events) = session.attach().await.unwrap();
        Self {
            dir,
            model,
            store,
            session,
            events,
        }
    }

    async fn start_with_updates(
        model: Model,
        compaction: Option<Compaction>,
        updates: ContextUpdates,
    ) -> Self {
        let world = Self::start(model, RunConfig::default(), compaction.clone()).await;
        let next = with_updates(
            engine(
                &world.workspace(""),
                world.model.clone(),
                RunConfig::default(),
                compaction,
            ),
            updates,
        );
        world.session.replace_engine(next).await.unwrap();
        world
    }

    fn workspace(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join("workspace").join(name)
    }

    async fn submit(&self, text: &str, budget: TaskBudgetLimits) -> TaskSnapshot {
        let request = TaskRequest {
            text: text.into(),
            budget,
            ..TaskRequest::default()
        };
        self.session.submit(request).await.unwrap()
    }

    async fn next(&mut self) -> SessionEvent {
        tokio::time::timeout(Duration::from_secs(20), self.events.recv())
            .await
            .expect("the session went quiet")
            .expect("the session ended")
    }

    async fn until(&mut self, wanted: impl Fn(&SessionEvent) -> bool) -> Vec<SessionEvent> {
        let mut seen = Vec::new();
        loop {
            seen.push(self.next().await);
            if wanted(seen.last().unwrap()) {
                return seen;
            }
        }
    }

    /// Collects events until the task has ended or is paused.
    async fn settled(&mut self) -> (TaskSnapshot, Vec<SessionEvent>) {
        let seen = self
            .until(|event| {
                matches!(event, SessionEvent::Task(task)
                    if task.status.is_terminal() || task.status == TaskStatus::PausedDecision)
            })
            .await;
        let Some(SessionEvent::Task(task)) = seen.last() else {
            unreachable!()
        };
        (task.clone(), seen)
    }

    async fn rollout(&self) -> Vec<Message> {
        self.session.snapshot().await.unwrap().rollout
    }
}

fn auto(max_steps: u32) -> TaskBudgetLimits {
    TaskBudgetLimits {
        auto_continue: true,
        max_steps: Some(max_steps),
        ..TaskBudgetLimits::default()
    }
}

fn process_body(task: &TaskSnapshot, output: &str) -> String {
    json!({"task_id": task.task_id, "result": output}).to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn process_results_persist_while_idle_and_reach_an_active_run_once() {
    let gate = Arc::new(Semaphore::new(0));
    let mut model = Model::new(|_| Turn::Text("Done."));
    model.gate = Some(gate.clone());
    let mut world = World::start(model, RunConfig::default(), None).await;
    world
        .session
        .notify_process("idle".into(), "idle output".into())
        .await
        .unwrap();
    assert!(world.model.requests.lock().unwrap().is_empty());
    let snapshot = world.session.snapshot().await.unwrap();
    assert!(snapshot.run.is_none());
    assert_eq!(snapshot.rollout.len(), 1);
    let task = world.submit("check output", auto(8)).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while world.model.requests.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(world
        .model
        .request(0)
        .iter()
        .any(|m| m.content.contains("idle output")));
    world
        .session
        .notify_process("active".into(), process_body(&task, "active output"))
        .await
        .unwrap();
    gate.add_permits(3);
    let (task, _) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(world.model.requests.lock().unwrap().len(), 2);
    assert!(world
        .model
        .request(1)
        .iter()
        .any(|m| m.content.contains("active output")));
    let before = task;
    for _ in 0..2 {
        world
            .session
            .notify_process(
                "completed".into(),
                process_body(&before, "completed output"),
            )
            .await
            .unwrap();
    }
    gate.add_permits(1);
    let (after, _) = world.settled().await;
    assert_eq!(after.task_id, before.task_id);
    assert_eq!(after.epoch_id, before.epoch_id);
    assert_eq!(after.budget, before.budget);
    assert_eq!(after.status, TaskStatus::Completed);
    assert_eq!(world.model.requests.lock().unwrap().len(), 3);
    let rollout = world.rollout().await;
    for text in ["idle output", "active output", "completed output"] {
        assert_eq!(
            rollout
                .iter()
                .filter(|m| m.control == Some(ControlKind::Inbox) && m.content.contains(text))
                .count(),
            1
        );
    }
    world.session.close().await;
    assert_eq!(world.store.load("s1").unwrap().unwrap().rollout, rollout);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_results_wait_for_user_answers_and_do_not_revive_cancelled_tasks() {
    let model = Model::new(|index| match index {
        0 => Turn::Call("ask_user", json!({"question":"continue?"})),
        _ => Turn::Text("finished"),
    });
    let mut world = World::start(model, RunConfig::default(), None).await;
    let task = world.submit("start", auto(8)).await;
    world.until(|event| matches!(event, SessionEvent::Task(task) if task.status == TaskStatus::WaitingInput)).await;
    let question = world.session.snapshot().await.unwrap().question.unwrap();
    world
        .session
        .notify_process(
            "waiting".into(),
            process_body(&task, "finished while waiting"),
        )
        .await
        .unwrap();
    let waiting = world.session.snapshot().await.unwrap();
    assert_eq!(waiting.question, Some(question.clone()));
    assert_eq!(world.model.requests.lock().unwrap().len(), 1);
    world
        .session
        .answer(&question.prompt_id, "yes")
        .await
        .unwrap();
    world.settled().await;
    assert_eq!(world.model.requests.lock().unwrap().len(), 2);
    assert!(world
        .model
        .request(1)
        .iter()
        .any(|m| m.content.contains("finished while waiting")));
    world.session.close().await;

    let mut world = World::start(Model::new(|_| Turn::Hang), RunConfig::default(), None).await;
    let task = world.submit("start", auto(8)).await;
    world.until(|event| matches!(event, SessionEvent::Run(event) if matches!(event.kind, mindcode_core::EventKind::ReasoningStarted { .. }))).await;
    world.session.cancel().await.unwrap();
    world.settled().await;
    world
        .session
        .notify_process("cancelled".into(), process_body(&task, "late result"))
        .await
        .unwrap();
    let cancelled = world.session.snapshot().await.unwrap();
    assert_eq!(cancelled.task.unwrap().status, TaskStatus::Cancelled);
    assert!(cancelled.run.is_none());
    assert_eq!(world.model.requests.lock().unwrap().len(), 1);
    world.session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn process_results_from_other_tasks_do_not_wake_or_extend_the_current_task() {
    for cancelled in [false, true] {
        let gate = Arc::new(Semaphore::new(0));
        let mut model = Model::new(|_| Turn::Text("done"));
        model.gate = Some(gate.clone());
        let mut world = World::start(model, RunConfig::default(), None).await;
        let previous = world.submit("previous task", auto(8)).await;
        world.until(|event| matches!(event, SessionEvent::Run(event) if matches!(event.kind, mindcode_core::EventKind::ReasoningStarted { .. }))).await;
        if cancelled {
            world.session.cancel().await.unwrap();
        } else {
            gate.add_permits(1);
        }
        world.settled().await;

        world.submit("current task", auto(8)).await;
        world.until(|event| matches!(event, SessionEvent::Run(event) if matches!(event.kind, mindcode_core::EventKind::ReasoningStarted { .. }))).await;
        world
            .session
            .notify_process(
                "old-active".into(),
                process_body(&previous, "old active result"),
            )
            .await
            .unwrap();
        gate.add_permits(3);
        let (completed, _) = world.settled().await;
        assert_eq!(completed.status, TaskStatus::Completed);
        assert_eq!(world.model.requests.lock().unwrap().len(), 2);

        for (id, body) in [
            ("old-idle", process_body(&previous, "old idle result")),
            ("unscoped", "result without task id".into()),
        ] {
            world.session.notify_process(id.into(), body).await.unwrap();
            let snapshot = world.session.snapshot().await.unwrap();
            assert_eq!(snapshot.task.as_ref(), Some(&completed));
            assert!(snapshot.run.is_none());
        }
        assert_eq!(world.model.requests.lock().unwrap().len(), 2);
        world.session.close().await;
        let saved = world.store.load("s1").unwrap().unwrap();
        for output in [
            "old active result",
            "old idle result",
            "result without task id",
        ] {
            assert_eq!(
                saved
                    .rollout
                    .iter()
                    .filter(|message| message.content.contains(output))
                    .count(),
                1
            );
        }
    }
}

fn write(index: usize) -> Turn {
    Turn::Call(
        "write",
        json!({"path": format!("f{index}.txt"), "content": "x"}),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn process_results_during_compaction_are_kept_and_wake_afterwards() {
    for same_task in [false, true] {
        let gate = Arc::new(Semaphore::new(0));
        let compaction = held_compaction(
            gate.clone(),
            Ok("earlier work finished"),
            100_000,
            Usage::default(),
        );
        let mut world = World::start(
            Model::new(|_| Turn::Text("done")),
            RunConfig::default(),
            Some(compaction),
        )
        .await;
        world
            .submit(
                &"Keep the background task results for the next turn. ".repeat(8),
                auto(8),
            )
            .await;
        let (completed, _) = world.settled().await;
        let session = world.session.clone();
        let compact = tokio::spawn(async move { session.compact().await });
        world
            .until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started))
            .await;
        let mut source = completed.clone();
        if !same_task {
            source.task_id = "previous-task".into();
        }
        world
            .session
            .notify_process(
                "during-compaction".into(),
                process_body(&source, "result after compaction began"),
            )
            .await
            .unwrap();
        assert_eq!(world.model.requests.lock().unwrap().len(), 1);
        gate.add_permits(1);
        compact.await.unwrap().unwrap();
        if same_task {
            world.settled().await;
            assert_eq!(world.model.requests.lock().unwrap().len(), 2);
        } else {
            let snapshot = world.session.snapshot().await.unwrap();
            assert_eq!(snapshot.task.as_ref(), Some(&completed));
            assert!(snapshot.run.is_none());
            assert_eq!(world.model.requests.lock().unwrap().len(), 1);
            world.submit("inspect saved output", auto(8)).await;
            world.settled().await;
        }
        assert_eq!(
            world
                .model
                .request(1)
                .iter()
                .filter(|message| message.content.contains("result after compaction began"))
                .count(),
            1
        );
        world.session.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_process_results_wake_only_after_successful_compaction() {
    for outcome in [
        CompactionState::Finished,
        CompactionState::Failed,
        CompactionState::Cancelled,
    ] {
        let gate = Arc::new(Semaphore::new(0));
        let reply = if outcome == CompactionState::Failed {
            Err("summary rejected")
        } else {
            Ok("earlier work finished")
        };
        let compaction = held_compaction(gate.clone(), reply, 1_000_000, Usage::default());
        let mut world = World::start(
            Model::new(|_| Turn::Text("done")),
            RunConfig::default(),
            Some(compaction),
        )
        .await;
        world
            .submit(
                &"Keep the background results for the next turn. ".repeat(10),
                auto(8),
            )
            .await;
        let (completed, _) = world.settled().await;
        let session = world.session.clone();
        let compact = tokio::spawn(async move { session.compact().await });
        world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
        let output = "oversized background result ".repeat(20_000);
        let body = process_body(&completed, &output);
        assert!(body.len() > 512 * 1024);
        world
            .session
            .notify_process("oversized".into(), body)
            .await
            .unwrap();
        // A body over the inbox limit is appended directly while compaction runs.
        assert!(world
            .rollout()
            .await
            .last()
            .unwrap()
            .content
            .contains(&output));
        assert_eq!(world.model.requests.lock().unwrap().len(), 1);
        if outcome == CompactionState::Cancelled {
            world.session.cancel().await.unwrap();
        } else {
            gate.add_permits(1);
        }
        assert_eq!(
            compact.await.unwrap().is_ok(),
            outcome == CompactionState::Finished
        );
        if outcome == CompactionState::Finished {
            let (task, _) = world.settled().await;
            assert_eq!(task.status, TaskStatus::Completed);
            assert_eq!(task.task_id, completed.task_id);
            assert_eq!(world.model.requests.lock().unwrap().len(), 2);
            assert_eq!(
                world
                    .model
                    .request(1)
                    .iter()
                    .filter(|message| message.content.contains(&output))
                    .count(),
                1
            );
        } else {
            let snapshot = world.session.snapshot().await.unwrap();
            assert_eq!(snapshot.task.as_ref(), Some(&completed));
            assert!(snapshot.run.is_none());
            assert_eq!(world.model.requests.lock().unwrap().len(), 1);
        }
        assert_eq!(
            world
                .session
                .snapshot()
                .await
                .unwrap()
                .compaction
                .unwrap()
                .state,
            outcome
        );
        world.session.close().await;
        let saved = world.store.load("s1").unwrap().unwrap();
        assert_eq!(
            saved
                .context()
                .iter()
                .filter(|message| message.content.contains(&output))
                .count(),
            1
        );
    }
}

fn roles(messages: &[Message]) -> Vec<Role> {
    messages.iter().map(|message| message.role).collect()
}

fn run_numbers(events: &[SessionEvent]) -> Vec<u32> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::RunStarted(run) => Some(run.run_number),
            _ => None,
        })
        .collect()
}

fn compactions(events: &[SessionEvent]) -> Vec<CompactionState> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::Compaction(status) => Some(status.state),
            _ => None,
        })
        .collect()
}

fn rejection<T: std::fmt::Debug>(result: Result<T, SessionError>) -> String {
    match result {
        Err(SessionError::Rejected(reason)) => reason,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_continues_across_runs_until_it_completes() {
    let model = Model::new(|index| {
        if index < 3 {
            write(index)
        } else {
            Turn::Text("all done")
        }
    });
    let config = RunConfig {
        max_steps: 2,
        ..RunConfig::default()
    };
    let mut world = World::start(model, config, None).await;
    let started = world.submit("write three files", auto(50)).await;
    assert_eq!(started.status, TaskStatus::Running);

    let (task, events) = world.settled().await;
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::Completed, "COMPLETE")
    );
    assert_eq!(task.task_id, started.task_id);
    assert_eq!(task.lifetime_usage.runs, 2);
    assert_eq!(task.lifetime_usage.steps, 4);
    assert_eq!(task.lifetime_usage.tool_calls, 3);
    assert_eq!(run_numbers(&events), [1, 2]);
    for index in 0..3 {
        assert!(world.workspace(&format!("f{index}.txt")).exists());
    }

    // The conversation holds what was said and done, and nothing else.
    let rollout = world.rollout().await;
    use Role::*;
    assert_eq!(
        roles(&rollout),
        [User, Assistant, Tool, Assistant, Tool, Assistant, Tool, Assistant]
    );
    assert!(rollout.iter().all(|message| message.control.is_none()));
    assert_eq!(rollout.last().unwrap().content, "all done");

    // Every committed message was announced with its index, in order.
    let announced: Vec<usize> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::Message { index, .. } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(announced, (0..8).collect::<Vec<_>>());

    // The second Run saw the whole history and was told to carry on.
    let first = world.model.request(0);
    assert_eq!(roles(&first), [System, User]);
    let resumed = world.model.request(2);
    assert_eq!(resumed.len(), 1 + 5 + 1);
    assert_eq!(
        resumed.last().unwrap().control,
        Some(ControlKind::Continuation)
    );
    assert_eq!(world.model.request(3).len(), 1 + 7 + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exhausted_budget_pauses_the_task_until_it_is_resumed() {
    let model = Model::new(|index| {
        if index < 3 {
            write(index)
        } else {
            Turn::Text("done")
        }
    });
    let mut world = World::start(model, RunConfig::default(), None).await;
    world.submit("write files", auto(2)).await;

    let (paused, _) = world.settled().await;
    assert_eq!(
        (paused.status, paused.reason.as_str()),
        (TaskStatus::PausedDecision, "RESOURCE_LIMIT")
    );
    assert_eq!(paused.epoch_usage.steps, 2);
    assert!(paused.checkpoint_id.is_some());
    let steer = world.session.steer(&paused.task_id, 1, "hurry").await;
    assert_eq!(rejection(steer), "the task is not running");

    let resumed = world
        .session
        .resume(Some("go on, one more file".into()), None)
        .await
        .unwrap();
    assert_eq!((resumed.status, resumed.epoch_id), (TaskStatus::Running, 2));
    assert_eq!(resumed.epoch_usage.steps, 0);

    let (task, events) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(task.epoch_usage.steps, 2);
    assert_eq!(task.lifetime_usage.steps, 4);
    assert_eq!(run_numbers(&events), [2]);
    assert!(world.workspace("f2.txt").exists());

    // The adjustment is ordinary user input, so no continuation note follows it.
    let request = world.model.request(2);
    let last = request.last().unwrap();
    assert_eq!(
        (last.content.as_str(), last.control),
        ("go on, one more file", None)
    );
    assert!(rejection(world.session.resume(None, None).await).contains("terminal"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_request_abandons_a_paused_task() {
    let model = Model::new(|index| {
        if index == 0 {
            write(0)
        } else {
            Turn::Text("fresh")
        }
    });
    let mut world = World::start(model, RunConfig::default(), None).await;
    let first = world.submit("first", auto(1)).await;
    let (paused, _) = world.settled().await;
    assert_eq!(paused.status, TaskStatus::PausedDecision);

    let second = world.submit("second", auto(5)).await;
    assert_ne!(second.task_id, first.task_id);
    let (abandoned, _) = world.settled().await;
    assert_eq!(
        (abandoned.task_id, abandoned.status),
        (first.task_id, TaskStatus::Abandoned)
    );
    let (task, _) = world.settled().await;
    assert_eq!(
        (task.task_id, task.status),
        (second.task_id, TaskStatus::Completed)
    );
    assert!(world.session.abandon().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn steering_makes_the_run_yield_and_is_delivered_to_the_next() {
    let gate = Arc::new(Semaphore::new(0));
    let mut model = Model::new(|index| {
        if index == 0 {
            write(0)
        } else {
            Turn::Text("done")
        }
    });
    model.gate = Some(gate.clone());
    let mut world = World::start(model, RunConfig::default(), None).await;
    let task = world.submit("write a file", auto(50)).await;
    world
        .until(|event| {
            matches!(event, SessionEvent::Run(event)
            if matches!(event.kind, mindcode_core::EventKind::ReasoningStarted { .. }))
        })
        .await;

    let stale = world.session.steer(&task.task_id, 2, "too late").await;
    assert_eq!(rejection(stale), "the run is no longer current");
    let blank = world.session.steer(&task.task_id, 1, "  ").await;
    assert_eq!(rejection(blank), "steering input must not be empty");
    world
        .session
        .steer_input(
            &task.task_id,
            1,
            "use another name",
            Some("queued-input".into()),
        )
        .await
        .unwrap();
    gate.add_permits(8);

    let (task, events) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(run_numbers(&events), [2]);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event,
                SessionEvent::Message { input_id: Some(id), message, .. }
                if id == "queued-input" && message.content == "use another name"
            ))
            .count(),
        1
    );

    // The write the model asked for never started; the user's input came first.
    assert!(!world.workspace("f0.txt").exists());
    let rollout = world.rollout().await;
    use Role::*;
    assert_eq!(roles(&rollout), [User, Assistant, Tool, User, Assistant]);
    assert_eq!(rollout[3].content, "use another name");
    let request = world.model.request(1);
    assert_eq!(request.last().unwrap(), &rollout[3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_holds_the_task_until_it_is_answered() {
    let model = Model::new(|index| match index {
        0 => Turn::Call(
            "ask_user",
            json!({
                "question": "which file?",
                "options": [{"label": "a.txt", "description": "The current file"}, {"label": "b.txt"}]
            }),
        ),
        _ => Turn::Text("thanks"),
    });
    let mut world = World::start(model, RunConfig::default(), None).await;
    let task = world.submit("clean up", auto(50)).await;
    world
        .until(|event| {
            matches!(event, SessionEvent::Task(task) if task.status == TaskStatus::WaitingInput)
        })
        .await;

    let snapshot = world.session.snapshot().await.unwrap();
    let question = snapshot.question.unwrap();
    assert_eq!(question.text, "which file?");
    assert_eq!(question.options.len(), 2);
    assert_eq!(question.options[0].label, "a.txt");
    assert_eq!(question.options[0].description, "The current file");
    assert!(question.options[1].description.is_empty());
    assert_eq!(snapshot.run.unwrap().run_number, 1);
    let steer = world.session.steer(&task.task_id, 1, "wait").await;
    assert!(rejection(steer).contains("waiting for an answer"));
    let wrong = world.session.answer("other", "a.txt").await;
    assert_eq!(rejection(wrong), "no such question is pending");

    world
        .session
        .answer(&question.prompt_id, "a.txt")
        .await
        .unwrap();
    let again = world.session.answer(&question.prompt_id, "b.txt").await;
    assert!(rejection(again).ends_with("is pending"));

    let (task, events) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert!(events.iter().any(|event| {
        matches!(event, SessionEvent::Task(task) if task.reason == "INPUT_RECEIVED")
    }));
    let rollout = world.rollout().await;
    use Role::*;
    assert_eq!(roles(&rollout), [User, Assistant, User, Assistant]);
    assert_eq!(
        rollout[1].content,
        "which file?\n\n1. a.txt — The current file\n2. b.txt"
    );
    assert_eq!(rollout[2].content, "a.txt");
    assert!(world.session.snapshot().await.unwrap().question.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn input_accepted_while_a_question_is_thought_up_is_not_held_behind_it() {
    let gate = Arc::new(Semaphore::new(0));
    let mut model = Model::new(|index| match index {
        0 => Turn::Call("ask_user", json!({"question": "which file?"})),
        _ => Turn::Text("done"),
    });
    model.gate = Some(gate.clone());
    let mut world = World::start(model, RunConfig::default(), None).await;
    let task = world.submit("clean up", auto(50)).await;
    world
        .until(|event| {
            matches!(event, SessionEvent::Run(event)
            if matches!(event.kind, mindcode_core::EventKind::ReasoningStarted { .. }))
        })
        .await;
    world
        .session
        .steer_input(&task.task_id, 1, "all of them", Some("queued-input".into()))
        .await
        .unwrap();
    gate.add_permits(8);

    let (task, events) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(run_numbers(&events), [2]);
    assert!(!events.iter().any(|event| {
        matches!(event, SessionEvent::Task(task) if task.status == TaskStatus::WaitingInput)
    }));
    assert!(events.iter().any(|event| matches!(event,
        SessionEvent::Message { input_id: Some(id), message, .. }
        if id == "queued-input" && message.content == "all of them"
    )));

    // The question stays on record and the input that was already given follows it.
    let rollout = world.rollout().await;
    use Role::*;
    assert_eq!(roles(&rollout), [User, Assistant, User, Assistant]);
    assert_eq!(rollout[1].content, "which file?");
    assert_eq!(rollout[2].content, "all of them");
    assert_eq!(world.model.request(1).last().unwrap(), &rollout[2]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_task_blocks_other_work_and_can_be_cancelled() {
    let mut world = World::start(Model::new(|_| Turn::Hang), RunConfig::default(), None).await;
    world.submit("never ends", auto(50)).await;
    world
        .until(|event| matches!(event, SessionEvent::RunStarted(_)))
        .await;

    let second = world.session.submit(TaskRequest {
        text: "another".into(),
        ..TaskRequest::default()
    });
    assert_eq!(rejection(second.await), "the session is busy");
    assert_eq!(
        rejection(world.session.compact().await),
        "the session is busy"
    );
    let blank = world.session.submit(TaskRequest::default()).await;
    assert_eq!(rejection(blank), "a task needs a non-empty request");

    world.session.cancel().await.unwrap();
    let (task, events) = world.settled().await;
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::Cancelled, "RUN_CANCELLED")
    );
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::RunEnded { error: Some(error), .. } if error.code == ErrorCode::Cancelled
    )));
    assert!(world.session.cancel().await.is_err());
    assert_eq!(roles(&world.rollout().await), [Role::User]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_dies_fails_the_task() {
    let mut world = World::start(Model::new(|_| Turn::Panic), RunConfig::default(), None).await;
    world.submit("boom", auto(50)).await;
    let (task, events) = world.settled().await;
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::FailedRuntime, "RUNTIME_ERROR")
    );
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::RunEnded { error: Some(error), .. } if error.code == ErrorCode::Internal
    )));
    // The session itself is unharmed.
    assert!(world.session.snapshot().await.unwrap().run.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_requests_save_redacted_notices_without_changing_model_history() {
    let mut world = World::start(
        Model::new(|_| Turn::NetworkError),
        RunConfig::default(),
        None,
    )
    .await;
    world.submit("first", auto(50)).await;
    let (task, _) = world.settled().await;
    assert_eq!(task.status, TaskStatus::FailedRuntime);
    world.submit("second", auto(50)).await;
    let (task, _) = world.settled().await;
    assert_eq!(task.status, TaskStatus::FailedRuntime);
    world.session.close().await;
    let saved = world.store.load("s1").unwrap().unwrap();
    assert_eq!(saved.notices.len(), 2);
    assert_eq!(
        saved.notices.iter().map(|n| n.after).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(saved
        .notices
        .iter()
        .all(|n| n.text.contains("network failed") && !n.text.contains("secret123")));
    assert!(saved
        .context()
        .iter()
        .all(|message| !message.content.contains("network failed")));
    assert!(world
        .model
        .request(1)
        .iter()
        .all(|message| !message.content.contains("network failed")));
    assert_eq!(
        saved
            .context()
            .iter()
            .filter(|m| m.role == Role::User)
            .count(),
        2
    );
}

/// A file large enough to push a small context window over its threshold.
fn big_file(world: &World) {
    let line = "0123456789012345678901234567890123456789\n";
    std::fs::write(world.workspace("big.txt"), line.repeat(700)).unwrap();
}

fn read_big() -> Turn {
    Turn::Call("read", json!({"path": "big.txt"}))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_context_is_compacted_and_the_task_carries_on() {
    let (summarizer, compaction) = FixedSummary::compaction(Ok("read the big file"), 10_000);
    let model = Model::new(|index| {
        if index == 0 {
            read_big()
        } else {
            Turn::Text("done")
        }
    });
    let mut world = World::start(model, RunConfig::default(), Some(compaction)).await;
    big_file(&world);
    let initial = world.session.snapshot().await.unwrap().context_usage;
    assert_eq!((initial.used, initial.size), (0, 10_000));
    world.submit("look at big.txt", auto(50)).await;

    let (task, events) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(run_numbers(&events), [1, 2]);
    assert_eq!(
        compactions(&events),
        [CompactionState::Started, CompactionState::Finished]
    );
    let statuses = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::Compaction(status) => Some(status),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(statuses[0].id, statuses[1].id);
    assert!(statuses
        .iter()
        .all(|status| status.trigger == CompactionTrigger::Automatic));
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 1);
    let snapshot = world.session.snapshot().await.unwrap();
    assert_eq!(snapshot.context_usage.size, 10_000);
    assert!(snapshot.context_usage.used < 8_000);
    assert!(
        snapshot.context_usage.used < mindcode_core::estimate_message_tokens(&snapshot.rollout)
    );
    assert!(events.iter().any(|event| matches!(event,
        SessionEvent::ContextUsage(usage) if usage.used >= 8_000 && usage.size == 10_000
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::RunEnded {
            boundary: Some(mindcode_core::BoundaryReason::ContextPressure),
            ..
        }
    )));

    {
        let requests = summarizer.requests.lock().unwrap();
        assert_eq!(requests[0].0[0], Message::system("You are the test agent."));
        assert_eq!(requests[0].0[1], Message::user("look at big.txt"));
        assert_eq!(requests[0].2, SummaryStrategy::InContext);
        assert_eq!(requests[0].1, 1250);
        assert_eq!(
            requests[0]
                .0
                .iter()
                .filter(|m| m.role == Role::System)
                .count(),
            1
        );
    }

    // The original system prompt precedes the replacement and continuation.
    let request = world.model.request(1);
    use Role::*;
    assert_eq!(roles(&request), [System, User, User]);
    assert_eq!(
        request[1].content,
        "[conversation summary]\nread the big file"
    );
    assert_eq!(request[1].control, Some(ControlKind::Summary));
    assert_eq!(request[2].control, Some(ControlKind::Continuation));

    // People still see everything.
    let rollout = world.rollout().await;
    assert_eq!(roles(&rollout), [User, Assistant, Tool, Assistant]);
    world.session.close().await;
    let saved = world.store.load("s1").unwrap().unwrap();
    assert_eq!(saved.rollout, rollout);
    assert_eq!(saved.replacement.unwrap().covered, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_compaction_pauses_the_task() {
    let (_, compaction) = FixedSummary::compaction(Err("model unavailable"), 10_000);
    let model = Model::new(|_| read_big());
    let mut world = World::start(model, RunConfig::default(), Some(compaction)).await;
    big_file(&world);
    world.submit("look at big.txt", auto(50)).await;

    let (task, events) = world.settled().await;
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::PausedDecision, "CONTEXT_COMPACTION_FAILED")
    );
    assert_eq!(
        compactions(&events),
        [CompactionState::Started, CompactionState::Failed]
    );
    let snapshot = world.session.snapshot().await.unwrap();
    assert!(!snapshot.compacting && snapshot.run.is_none());
    assert_eq!(
        snapshot.compaction.unwrap().reason.as_deref(),
        Some("model unavailable")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reported_summary_output_over_budget_does_not_replace_history() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let compaction = Compaction {
        policy: ContextPolicy {
            max_tokens: 10_000,
            ..ContextPolicy::default()
        },
        summarizer: Arc::new(HeldSummary {
            gate: Arc::new(Semaphore::new(1)),
            result: SummaryResult {
                content: Ok("summary".into()),
                usage: Usage {
                    output_tokens: 1_251,
                    ..Usage::default()
                },
            },
            requests: requests.clone(),
        }),
    };
    let model = Model::new(|_| read_big());
    let mut world = World::start(model, RunConfig::default(), Some(compaction)).await;
    big_file(&world);
    world.submit("look at big.txt", auto(50)).await;

    let (task, events) = world.settled().await;
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::PausedDecision, "CONTEXT_COMPACTION_FAILED")
    );
    assert_eq!(run_numbers(&events), [1]);
    assert_eq!(requests.lock().unwrap().len(), 1);
    world.session.close().await;
    assert!(world
        .store
        .load("s1")
        .unwrap()
        .unwrap()
        .replacement
        .is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn reported_sizes_prevent_repeated_compaction() {
    // The model reports every context as over the threshold, however small
    // the session estimates it: compaction is tried once, then given up.
    let (summarizer, compaction) = FixedSummary::compaction(Ok("short"), 10_000);
    let mut model = Model::new(|index| {
        Turn::Call(
            "read",
            json!({"path": "big.txt", "start_line": index + 1, "end_line": index + 1}),
        )
    });
    model.usage.input_tokens = 9000;
    let mut world = World::start(model, RunConfig::default(), Some(compaction)).await;
    big_file(&world);
    world.submit("look at big.txt", auto(50)).await;

    let (task, events) = world.settled().await;
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::PausedDecision, "CONTEXT_CAPACITY_EXCEEDED")
    );
    assert_eq!(run_numbers(&events), [1, 2]);
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 1);
    assert_eq!(task.lifetime_usage.steps, 2);
    assert_eq!(
        world.session.snapshot().await.unwrap().usage.input_tokens,
        18_000
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn compaction_on_request_works_between_tasks() {
    let (_, compaction) = FixedSummary::compaction(Ok("greeted"), 100_000);
    let model = Model::new(|_| Turn::Text("hello"));
    let mut world = World::start(model, RunConfig::default(), Some(compaction)).await;
    assert_eq!(
        rejection(world.session.compact().await),
        "there is nothing to compact"
    );
    world.submit("Please greet me, remembering that this conversation will later continue from compacted context.", auto(50)).await;
    world.settled().await;

    let status = world.session.compact().await.unwrap();
    assert_eq!(status.trigger, CompactionTrigger::Manual);
    assert_eq!(status.state, CompactionState::Finished);
    assert!(status.after_tokens.unwrap() < status.before_tokens);
    let saved = world.store.load("s1").unwrap().unwrap();
    assert_eq!(saved.rollout.len(), 2);
    let replacement = saved.replacement.unwrap();
    assert_eq!(replacement.covered, 2);
    assert_eq!(replacement.messages.len(), 1);
    assert_eq!(replacement.messages[0].control, Some(ControlKind::Summary));
    assert_eq!(
        rejection(world.session.compact().await),
        "there is nothing to compact"
    );
    world.submit("hi again", auto(50)).await;
    world.settled().await;
    let request = world.model.request(1);
    let contents: Vec<&str> = request.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(
        contents[1..],
        ["[conversation summary]\ngreeted", "hi again"]
    );
    assert_eq!(world.rollout().await.len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn primary_compaction_keeps_system_and_is_not_rejected_by_local_estimates() {
    for system_length in [4_000, 48_000] {
        let (summarizer, compaction) = FixedSummary::compaction(Ok("earlier work"), 10_000);
        let world = World::start(
            Model::new(|_| panic!("manual compaction must not start a task")),
            RunConfig::default(),
            Some(compaction.clone()),
        )
        .await;
        let system = "s".repeat(system_length);
        let mut replacement = engine(
            &world.workspace(""),
            world.model.clone(),
            RunConfig::default(),
            Some(compaction),
        );
        replacement.system_prompt = system.clone();
        let runtime = replacement.runtime.clone();
        world.session.replace_engine(replacement).await.unwrap();
        world
            .session
            .notify_process("evidence".into(), "preserve earlier evidence ".repeat(20))
            .await
            .unwrap();
        let before = world.session.snapshot().await.unwrap();
        let mut normal = vec![Message::system(system.clone())];
        normal.extend(before.rollout.clone());
        let before_tokens = runtime.estimate_tokens(&normal, &[]);

        let result = world.session.compact().await;
        let after = world.session.snapshot().await.unwrap();
        let status = after.compaction.unwrap();
        assert_eq!(status.before_tokens, before_tokens);
        assert_eq!(after.rollout, before.rollout);
        result.unwrap();
        {
            let captured = summarizer.requests.lock().unwrap();
            assert_eq!(captured.len(), 1);
            assert_eq!(captured[0].0, normal);
            assert_eq!(captured[0].2, SummaryStrategy::InContext);
        }
        assert_eq!(status.state, CompactionState::Finished);
        assert_eq!(
            status.after_tokens,
            Some(runtime.estimate_tokens(
                &[
                    Message::system(system),
                    Message::control(ControlKind::Summary, "[conversation summary]\nearlier work"),
                ],
                &[],
            ))
        );
        assert!(world.model.requests.lock().unwrap().is_empty());
        world.session.close().await;
    }
}

async fn world_with_history_for_submission(compaction: Compaction) -> World {
    let mut world = World::start(
        Model::new(|_| Turn::Text("done")),
        RunConfig::default(),
        Some(compaction),
    )
    .await;
    world.submit("finish the earlier task", auto(5)).await;
    world.settled().await;
    world
        .session
        .notify_process("earlier-evidence".into(), "x".repeat(32_000))
        .await
        .unwrap();
    world
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_request_stays_outside_compaction_until_it_is_accepted() {
    let gate = Arc::new(Semaphore::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut compaction =
        held_compaction(gate.clone(), Ok("earlier work"), 10_000, Usage::default());
    compaction.summarizer = Arc::new(HeldSummary {
        gate: gate.clone(),
        result: SummaryResult {
            content: Ok("earlier work".into()),
            usage: Usage::default(),
        },
        requests: requests.clone(),
    });
    let mut world = world_with_history_for_submission(compaction).await;
    let before = world.session.snapshot().await.unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let session = world.session.clone();
    let pending = "NEW REQUEST: return only the literal JSON {\"count\":731}";
    let submit = tokio::spawn(async move {
        session
            .submit_with(
                TaskRequest {
                    text: pending.into(),
                    budget: auto(5),
                    ..TaskRequest::default()
                },
                move || {
                    count.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await
    });
    world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
    let during = world.session.snapshot().await.unwrap();
    assert!(during.compacting && during.run.is_none());
    assert_eq!(during.task, before.task);
    assert_eq!(during.rollout, before.rollout);
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    assert!(!submit.is_finished());
    assert_eq!(
        rejection(
            world
                .session
                .submit(TaskRequest {
                    text: "a concurrent request".into(),
                    ..TaskRequest::default()
                })
                .await
        ),
        "the session is busy"
    );

    gate.add_permits(1);
    let task = submit.await.unwrap().unwrap();
    assert_ne!(task.task_id, before.task.unwrap().task_id);
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    let (completed, _) = world.settled().await;
    assert_eq!(completed.task_id, task.task_id);
    assert_eq!(completed.status, TaskStatus::Completed);
    {
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0][0], Message::system("You are the test agent."));
        assert_eq!(captured[0][1..], before.rollout);
        assert!(captured[0]
            .iter()
            .all(|message| !message.content.contains(pending)));
    }
    let normal = world.model.request(1);
    assert_eq!(
        normal,
        [
            Message::system("You are the test agent."),
            Message::control(ControlKind::Summary, "[conversation summary]\nearlier work"),
            Message::user(pending),
        ]
    );
    world.session.close().await;
    let saved = world.store.load("s1").unwrap().unwrap();
    assert_eq!(saved.replacement.unwrap().covered, before.rollout.len());
    assert_eq!(saved.rollout[before.rollout.len()], Message::user(pending));
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_or_cancelled_submission_does_not_accept_input_or_renew_the_task() {
    for outcome in ["failed", "cancelled", "closed", "save_failed"] {
        let gate = Arc::new(Semaphore::new(0));
        let content = if outcome == "failed" {
            Err("invalid handoff")
        } else {
            Ok("earlier work")
        };
        let compaction = held_compaction(gate.clone(), content, 10_000, Usage::default());
        let mut world = World::start(
            Model::new(write),
            RunConfig {
                max_steps: 1,
                ..RunConfig::default()
            },
            Some(compaction),
        )
        .await;
        world
            .submit(
                "start the earlier task",
                TaskBudgetLimits {
                    max_steps: Some(5),
                    ..TaskBudgetLimits::default()
                },
            )
            .await;
        assert_eq!(world.settled().await.0.status, TaskStatus::PausedDecision);
        world
            .session
            .notify_process("earlier-evidence".into(), "x".repeat(32_000))
            .await
            .unwrap();
        let before = world.session.snapshot().await.unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        let session = world.session.clone();
        let submit = tokio::spawn(async move {
            session
                .submit_with(
                    TaskRequest {
                        text: "new unaccepted input".into(),
                        budget: auto(20),
                        ..TaskRequest::default()
                    },
                    move || {
                        count.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .await
        });
        world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
        let temporary = world.dir.path().join("conversations/s1.json.tmp");
        match outcome {
            "cancelled" => world.session.cancel().await.unwrap(),
            "closed" => world.session.close().await,
            "save_failed" => {
                std::fs::create_dir(&temporary).unwrap();
                gate.add_permits(1);
            }
            _ => gate.add_permits(1),
        }
        let error = rejection(submit.await.unwrap());
        assert!(
            error.contains("input was not accepted"),
            "{outcome}: {error}"
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 0, "{outcome}");
        assert_eq!(world.model.requests.lock().unwrap().len(), 1, "{outcome}");
        if outcome != "closed" {
            let after = world.session.snapshot().await.unwrap();
            assert_eq!(after.task, before.task, "{outcome}");
            assert_eq!(after.rollout, before.rollout, "{outcome}");
            assert!(!after.compacting && after.run.is_none(), "{outcome}");
            if outcome == "save_failed" {
                std::fs::remove_dir(temporary).unwrap();
            }
            world.session.close().await;
        }
        let saved = world.store.load("s1").unwrap().unwrap();
        assert_eq!(saved.rollout, before.rollout, "{outcome}");
        assert!(saved.replacement.is_none(), "{outcome}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_new_input_and_criteria_are_rejected_before_any_model_call() {
    for criteria_only in [false, true] {
        let (summarizer, compaction) = FixedSummary::compaction(Ok("unused"), 10_000);
        let world = World::start(
            Model::new(|_| panic!("the input cannot fit")),
            RunConfig::default(),
            Some(compaction),
        )
        .await;
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        let error = rejection(
            world
                .session
                .submit_with(
                    TaskRequest {
                        text: if criteria_only {
                            "short request".into()
                        } else {
                            "x".repeat(40_000)
                        },
                        criteria: if criteria_only {
                            vec![AcceptanceCriterion {
                                id: "large".into(),
                                description: "required evidence ".repeat(3_000),
                                required: true,
                            }]
                        } else {
                            Vec::new()
                        },
                        ..TaskRequest::default()
                    },
                    move || {
                        count.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .await,
        );
        assert!(error.contains("input was not accepted"), "{error}");
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
        assert_eq!(summarizer.calls.load(Ordering::Relaxed), 0);
        assert!(world.model.requests.lock().unwrap().is_empty());
        let snapshot = world.session.snapshot().await.unwrap();
        assert!(snapshot.task.is_none() && snapshot.rollout.is_empty());
        assert!(!snapshot.compacting && snapshot.compaction.is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_compaction_rejects_new_input_without_replacing_the_previous_task() {
    let (summarizer, mut compaction) = FixedSummary::compaction(Ok("unused"), 10_000);
    compaction.policy.auto_compact = false;
    let world = world_with_history_for_submission(compaction).await;
    let before = world.session.snapshot().await.unwrap();
    let error = rejection(
        world
            .session
            .submit(TaskRequest {
                text: "new request".into(),
                ..TaskRequest::default()
            })
            .await,
    );
    assert!(error.contains("input was not accepted"), "{error}");
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 0);
    let after = world.session.snapshot().await.unwrap();
    assert_eq!(after.task, before.task);
    assert_eq!(after.rollout, before.rollout);
    assert!(after.compaction.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn estimated_candidate_size_does_not_reject_a_completed_summary() {
    let summary = "s".repeat(4_000);
    let (summarizer, compaction) = FixedSummary::compaction(Ok(&summary), 10_000);
    let mut world = world_with_history_for_submission(compaction.clone()).await;
    let runtime = engine(
        &world.workspace(""),
        world.model.clone(),
        RunConfig::default(),
        Some(compaction),
    )
    .runtime;
    let candidate_size = |text: &str, handoff: &str| {
        runtime.estimate_tokens(
            &[
                Message::system("You are the test agent."),
                Message::control(
                    ControlKind::Summary,
                    format!("[conversation summary]\n{handoff}"),
                ),
                Message::user(text),
            ],
            &[],
        )
    };
    let pending = (0..32_000)
        .step_by(100)
        .map(|length| "x".repeat(length))
        .find(|text| candidate_size(text, "") < 8_000 && candidate_size(text, &summary) >= 8_000)
        .expect("a request that fits alone but not together with this summary");
    let before = world.session.snapshot().await.unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let task = world
        .session
        .submit_with(
            TaskRequest {
                text: pending.clone(),
                ..TaskRequest::default()
            },
            move || {
                count.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await
        .unwrap();
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 1);
    assert_ne!(task.task_id, before.task.unwrap().task_id);
    let (task, _) = world.settled().await;
    assert_eq!(task.reason, "CONTEXT_COMPACTION_REQUIRED");
    let after = world.session.snapshot().await.unwrap();
    assert_eq!(after.rollout.last(), Some(&Message::user(pending)));
    assert_eq!(after.compaction.unwrap().state, CompactionState::Finished);
    world.session.close().await;
    assert!(world
        .store
        .load("s1")
        .unwrap()
        .unwrap()
        .replacement
        .is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn checked_close_cancels_work_and_preserves_the_conversation() {
    let mut world = World::start(Model::new(|_| Turn::Hang), RunConfig::default(), None).await;
    world.submit("preserve this request", auto(5)).await;
    world
        .until(|event| matches!(event, SessionEvent::RunStarted(_)))
        .await;
    tokio::time::timeout(Duration::from_secs(5), world.session.close_checked())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        world.session.snapshot().await.unwrap_err(),
        SessionError::Closed
    );
    let saved = world.store.load("s1").unwrap().unwrap();
    assert!(saved
        .rollout
        .iter()
        .any(|message| message == &Message::user("preserve this request")));
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = world.events.recv().await {
            assert!(!matches!(event, SessionEvent::SaveFailed(_)));
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn checked_close_retains_unsaved_history_until_a_retry_succeeds() {
    let mut world = World::start(Model::new(|_| Turn::Hang), RunConfig::default(), None).await;
    let temporary = world.dir.path().join("conversations/s1.json.tmp");
    std::fs::create_dir_all(&temporary).unwrap();
    world
        .session
        .notify_process("last-result".into(), "preserve this result".into())
        .await
        .unwrap();
    let expected = world.rollout().await;
    while world.events.try_recv().is_ok() {}

    let error = world.session.close_checked().await.unwrap_err();
    assert!(!error.is_empty());
    let mut failed = false;
    while let Ok(event) = world.events.try_recv() {
        assert!(matches!(event, SessionEvent::SaveFailed(reason) if reason == error));
        failed = true;
    }
    assert!(failed);
    assert!(!world.events.is_closed());
    assert_eq!(
        world
            .session
            .submit(TaskRequest {
                text: "must not start".into(),
                ..TaskRequest::default()
            })
            .await
            .unwrap_err(),
        SessionError::Closed
    );
    assert!(world.model.requests.lock().unwrap().is_empty());
    assert!(world.store.load("s1").unwrap().is_none());

    std::fs::remove_dir(&temporary).unwrap();
    world.session.close_checked().await.unwrap();
    assert_eq!(world.store.load("s1").unwrap().unwrap().rollout, expected);
    assert!(world.events.recv().await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn unchecked_close_still_ends_after_a_save_failure() {
    let mut world = World::start(Model::new(|_| Turn::Hang), RunConfig::default(), None).await;
    std::fs::create_dir_all(world.dir.path().join("conversations/s1.json.tmp")).unwrap();
    world
        .session
        .notify_process("last-result".into(), "unsaved result".into())
        .await
        .unwrap();
    world.session.close().await;
    let mut failed = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = world.events.recv().await {
            failed |= matches!(event, SessionEvent::SaveFailed(_));
        }
    })
    .await
    .unwrap();
    assert!(failed);
    assert_eq!(
        world.session.snapshot().await.unwrap_err(),
        SessionError::Closed
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_restores_the_conversation_but_no_task() {
    let mut model = Model::new(|_| Turn::Text("first answer"));
    model.usage = Usage {
        input_tokens: 10,
        output_tokens: 5,
        cached_input_tokens: 0,
    };
    let mut world = World::start(model, RunConfig::default(), None).await;
    world.submit("first question", auto(50)).await;
    world.settled().await;
    world.session.close().await;
    assert_eq!(
        world.session.snapshot().await.unwrap_err(),
        SessionError::Closed
    );
    assert_eq!(world.store.list().unwrap(), ["s1"]);

    let conversation = world.store.load("s1").unwrap().unwrap();
    assert_eq!(conversation.rollout.len(), 2);
    assert_eq!(conversation.usage.input_tokens, 10);

    let model = Arc::new(Model::new(|_| Turn::Text("second answer")));
    let session = Session::spawn(
        conversation,
        engine(
            &world.workspace(""),
            model.clone(),
            RunConfig::default(),
            None,
        ),
        SessionConfig {
            agent_id: "main".into(),
            store: Some(world.store.clone()),
        },
    );
    let (snapshot, events) = session.attach().await.unwrap();
    assert_eq!(session.id(), "s1");
    assert!(snapshot.task.is_none() && snapshot.run.is_none());
    assert_eq!(snapshot.rollout.len(), 2);
    world.session = session;
    world.events = events;

    world.submit("second question", auto(50)).await;
    world.settled().await;
    let contents: Vec<String> = model.request(0).into_iter().map(|m| m.content).collect();
    assert_eq!(
        contents[1..],
        ["first question", "first answer", "second question"]
    );

    // Dropping the last handle ends the session and leaves everything saved.
    let World {
        session,
        mut events,
        store,
        ..
    } = world;
    drop(session);
    while events.recv().await.is_some() {}
    assert_eq!(store.load("s1").unwrap().unwrap().rollout.len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_engine_is_replaced_only_between_tasks() {
    let model = Model::new(|index| {
        if index == 0 {
            write(0)
        } else {
            Turn::Text("old")
        }
    });
    let mut world = World::start(model, RunConfig::default(), None).await;
    world.submit("first", auto(1)).await;
    world.settled().await;

    let replacement = Arc::new(Model::new(|_| Turn::Text("new")));
    let next = engine(
        &world.workspace(""),
        replacement.clone(),
        RunConfig::default(),
        None,
    );
    let paused = world.session.replace_engine(next.clone()).await;
    assert_eq!(rejection(paused), "the current task has not ended");

    world.session.abandon().await.unwrap();
    world.session.replace_engine(next).await.unwrap();
    world.submit("second", auto(5)).await;
    let (task, _) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Abandoned);
    let (task, _) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(world.rollout().await.last().unwrap().content, "new");
    assert_eq!(replacement.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn context_disclosures_survive_tasks_restart_and_engine_replacement() {
    let updates = disclosures("review: check a change");
    let mut world =
        World::start_with_updates(Model::new(|_| Turn::Text("done")), None, updates.clone()).await;
    for text in ["first", "second"] {
        world.submit(text, auto(10)).await;
        let (task, _) = world.settled().await;
        assert_eq!(task.status, TaskStatus::Completed);
        assert_eq!(disclosure_counts(&world.rollout().await), [0, 1]);
    }
    assert_eq!(disclosure_counts(&world.model.request(0)), [0, 1]);
    assert_eq!(disclosure_counts(&world.model.request(1)), [0, 1]);
    world.session.close().await;
    let conversation = world.store.load("s1").unwrap().unwrap();
    assert_eq!(disclosure_counts(&conversation.rollout), [0, 1]);

    let next_engine = || {
        with_updates(
            engine(
                &world.workspace(""),
                world.model.clone(),
                RunConfig::default(),
                None,
            ),
            updates.clone(),
        )
    };
    let restored = next_engine();
    let replacement = next_engine();
    let session = Session::spawn(
        conversation,
        restored,
        SessionConfig {
            agent_id: "main".into(),
            store: Some(world.store.clone()),
        },
    );
    let (_, events) = session.attach().await.unwrap();
    world.session = session;
    world.events = events;
    world.submit("after restart", auto(10)).await;
    world.settled().await;
    assert_eq!(disclosure_counts(&world.rollout().await), [0, 1]);

    world.session.replace_engine(replacement).await.unwrap();
    world.submit("after replacement", auto(10)).await;
    world.settled().await;
    assert_eq!(disclosure_counts(&world.rollout().await), [0, 1]);
    assert_eq!(disclosure_counts(&world.model.request(3)), [0, 1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn context_disclosures_are_restored_after_manual_and_automatic_compaction() {
    for automatic in [false, true] {
        let window = if automatic { 10_000 } else { 100_000 };
        let (summarizer, compaction) = FixedSummary::compaction(Ok("work so far"), window);
        let model = Model::new(move |index| {
            if automatic && index == 0 {
                read_big()
            } else {
                Turn::Text("done")
            }
        });
        let mut world = World::start_with_updates(
            model,
            Some(compaction),
            disclosures("review: check a change"),
        )
        .await;
        big_file(&world);
        world.submit("look at big.txt", auto(50)).await;
        let (task, _) = world.settled().await;
        assert_eq!(task.status, TaskStatus::Completed);
        if !automatic {
            world.session.compact().await.unwrap();
            world.submit("continue", auto(50)).await;
            let (task, _) = world.settled().await;
            assert_eq!(task.status, TaskStatus::Completed);
        }

        assert_eq!(summarizer.calls.load(Ordering::Relaxed), 1);
        assert_eq!(disclosure_counts(&world.model.request(0)), [0, 1]);
        assert_eq!(disclosure_counts(&world.model.request(1)), [0, 1]);
        assert_eq!(disclosure_counts(&world.rollout().await), [0, 1]);
        let request = world.model.request(1);
        assert_eq!(request[1].control, Some(ControlKind::Skills));
        assert_eq!(request[2].control, Some(ControlKind::Summary));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_context_disclosures_do_not_cause_repeated_compaction() {
    let (summarizer, compaction) = FixedSummary::compaction(Ok("short"), 10_000);
    let world = World::start_with_updates(
        Model::new(|_| panic!("the index already exceeds the context window")),
        Some(compaction),
        disclosures(&"s".repeat(28_000)),
    )
    .await;
    let error = rejection(
        world
            .session
            .submit(TaskRequest {
                text: "hello".into(),
                budget: auto(50),
                ..TaskRequest::default()
            })
            .await,
    );
    assert!(error.contains("input was not accepted"), "{error}");
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 0);
    assert!(world.model.requests.lock().unwrap().is_empty());
    let snapshot = world.session.snapshot().await.unwrap();
    assert!(snapshot.task.is_none() && snapshot.run.is_none());
    assert!(snapshot.rollout.is_empty());
    assert!(!snapshot.compacting && snapshot.compaction.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn disclosures_growing_after_admission_do_not_compact_unprocessed_input() {
    // Submission capacity is checked first, then disclosures are committed
    // before the input, checked at launch, and checked before reasoning.
    for grow_on_scan in [2, 3, 4] {
        let scans = Arc::new(AtomicUsize::new(0));
        let observed = scans.clone();
        let updates: ContextUpdates = Arc::new(move |messages| {
            let scan = observed.fetch_add(1, Ordering::SeqCst) + 1;
            if scan < grow_on_scan
                || messages
                    .iter()
                    .any(|message| message.control == Some(ControlKind::Skills))
            {
                Vec::new()
            } else {
                vec![Message::control(
                    ControlKind::Skills,
                    "new skill descriptions ".repeat(2_000),
                )]
            }
        });
        let (summarizer, compaction) = FixedSummary::compaction(Ok("must not summarize"), 10_000);
        let mut world = World::start_with_updates(
            Model::new(|_| panic!("the enlarged disclosures prevent the first model call")),
            Some(compaction),
            updates,
        )
        .await;
        let input = "Keep this newly accepted request verbatim until a model has processed it.";
        let accepted = world.submit(input, auto(5)).await;
        let (task, events) = world.settled().await;
        assert_eq!(task.task_id, accepted.task_id);
        assert_eq!(task.status, TaskStatus::PausedDecision);
        assert_eq!(task.reason, "CONTEXT_COMPACTION_REQUIRED");
        assert_eq!(task.lifetime_usage.steps, 0);
        assert_eq!(
            scans.load(Ordering::SeqCst),
            if grow_on_scan <= 3 { 3 } else { 5 }
        );
        assert_eq!(
            run_numbers(&events),
            if grow_on_scan <= 3 { vec![] } else { vec![1] }
        );
        assert!(compactions(&events).is_empty());
        assert_eq!(summarizer.calls.load(Ordering::Relaxed), 0);
        assert!(world.model.requests.lock().unwrap().is_empty());
        let snapshot = world.session.snapshot().await.unwrap();
        assert!(!snapshot.compacting && snapshot.compaction.is_none());
        assert_eq!(snapshot.rollout.len(), 2);
        let user_index = usize::from(grow_on_scan == 2);
        assert_eq!(snapshot.rollout[user_index], Message::user(input));
        assert_eq!(
            snapshot.rollout[1 - user_index].control,
            Some(ControlKind::Skills)
        );
        world.session.close().await;
        let saved = world.store.load("s1").unwrap().unwrap();
        assert!(saved.replacement.is_none());
        assert_eq!(saved.rollout, snapshot.rollout);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_compaction_keeps_the_original_run_limits_without_auto_continue() {
    for tool_limit in [None, Some(2)] {
        let (summarizer, compaction) = FixedSummary::compaction(Ok("read the file"), 10_000);
        let model = Model::new(|index| if index == 0 { read_big() } else { write(index) });
        let config = RunConfig {
            max_steps: 3,
            max_tool_calls: tool_limit,
            ..RunConfig::default()
        };
        let mut world = World::start(model, config, Some(compaction)).await;
        big_file(&world);
        let budget = TaskBudgetLimits::default();
        assert!(!budget.auto_continue);
        let started = world
            .submit("read the file, then write the results", budget)
            .await;
        let (task, events) = world.settled().await;
        let allowed = tool_limit.unwrap_or(3);
        assert_eq!(task.status, TaskStatus::PausedDecision);
        assert_eq!(task.task_id, started.task_id);
        assert_eq!(task.epoch_id, started.epoch_id);
        assert_eq!(task.budget, started.budget);
        assert_eq!(run_numbers(&events), [1, 2]);
        assert_eq!(task.lifetime_usage.steps, 3);
        assert_eq!(task.lifetime_usage.tool_calls, allowed);
        let budgets = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Run(event) => match event.kind {
                    mindcode_core::EventKind::BudgetSnapshot {
                        max_steps,
                        max_tool_calls,
                        ..
                    } => Some((max_steps, max_tool_calls)),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            budgets,
            [(3, tool_limit), (2, tool_limit.map(|limit| limit - 1))]
        );
        assert_eq!(summarizer.calls.load(Ordering::Relaxed), 1);
        assert!(world.workspace("f1.txt").exists());
        assert_eq!(world.workspace("f2.txt").exists(), tool_limit.is_none());
        assert!(!world.workspace("f3.txt").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_compaction_respects_the_task_run_limit() {
    let (summarizer, compaction) = FixedSummary::compaction(Ok("read the file"), 10_000);
    let mut world = World::start(
        Model::new(|_| read_big()),
        RunConfig::default(),
        Some(compaction),
    )
    .await;
    big_file(&world);
    world
        .submit(
            "read the file",
            TaskBudgetLimits {
                max_runs: Some(1),
                ..TaskBudgetLimits::default()
            },
        )
        .await;
    let (task, events) = world.settled().await;
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::PausedDecision, "RESOURCE_LIMIT")
    );
    assert_eq!(run_numbers(&events), [1]);
    assert_eq!(task.lifetime_usage.runs, 1);
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn time_spent_compacting_consumes_the_original_run_deadline() {
    let gate = Arc::new(Semaphore::new(0));
    let compaction = held_compaction(gate, Ok("read the file"), 10_000, Usage::default());
    let config = RunConfig {
        total_timeout: Some(Duration::from_secs(1)),
        ..RunConfig::default()
    };
    let mut world = World::start(Model::new(|_| read_big()), config, Some(compaction)).await;
    big_file(&world);
    world
        .submit("read the file", TaskBudgetLimits::default())
        .await;
    world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
    let before = world.session.snapshot().await.unwrap().task.unwrap();
    let (task, events) = tokio::time::timeout(Duration::from_secs(3), world.settled())
        .await
        .unwrap();
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::PausedDecision, "RESOURCE_LIMIT")
    );
    assert!(run_numbers(&events).is_empty());
    assert_eq!(task.lifetime_usage.runs, 1);
    assert!(task.lifetime_usage.runtime_s > before.lifetime_usage.runtime_s);
    assert_eq!(world.model.requests.lock().unwrap().len(), 1);
    let snapshot = world.session.snapshot().await.unwrap();
    assert!(!snapshot.compacting);
    let status = snapshot.compaction.unwrap();
    assert_eq!(status.state, CompactionState::Failed);
    assert_eq!(
        status.reason.as_deref(),
        Some("context compaction timed out")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_shared_deadline_prevents_the_compaction_request() {
    let (summarizer, compaction) = FixedSummary::compaction(Ok("earlier work"), 10_000);
    let config = RunConfig {
        max_steps: 1,
        ..RunConfig::default()
    };
    let mut world = World::start(Model::new(write), config.clone(), Some(compaction.clone())).await;
    let mut replacement = engine(
        &world.workspace(""),
        world.model.clone(),
        config,
        Some(compaction),
    );
    let runtime = Arc::try_unwrap(replacement.runtime).ok().unwrap();
    let shared = Arc::new(mindcode_runtime::SharedBudget::new(None, None, None));
    replacement.runtime = Arc::new(runtime.with_shared_budget(shared.clone()));
    world.session.replace_engine(replacement).await.unwrap();
    world
        .submit("write a file", TaskBudgetLimits::default())
        .await;
    assert_eq!(world.settled().await.0.status, TaskStatus::PausedDecision);
    shared.reset(None, None, Some(Duration::ZERO));
    world
        .session
        .resume(Some("x".repeat(32_000)), None)
        .await
        .unwrap();
    let (task, events) = world.settled().await;
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::PausedDecision, "RESOURCE_LIMIT")
    );
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 0);
    assert!(run_numbers(&events).is_empty());
    assert_eq!(world.model.requests.lock().unwrap().len(), 1);
    assert_eq!(
        compactions(&events),
        [CompactionState::Started, CompactionState::Failed]
    );
    let status = world.session.snapshot().await.unwrap().compaction.unwrap();
    assert_eq!(
        status.reason.as_deref(),
        Some("context compaction timed out")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn disabling_automatic_compaction_still_allows_manual_compaction() {
    let (summarizer, mut compaction) = FixedSummary::compaction(Ok("read the file"), 10_000);
    compaction.policy.auto_compact = false;
    let mut world = World::start(
        Model::new(|_| read_big()),
        RunConfig::default(),
        Some(compaction),
    )
    .await;
    big_file(&world);
    world.submit("read the file", auto(50)).await;
    let (task, events) = world.settled().await;
    assert_eq!(
        (task.status, task.reason.as_str()),
        (TaskStatus::PausedDecision, "CONTEXT_COMPACTION_REQUIRED")
    );
    assert_eq!(run_numbers(&events), [1]);
    assert!(compactions(&events).is_empty());
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 0);
    world.session.compact().await.unwrap();
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 1);
    let snapshot = world.session.snapshot().await.unwrap();
    assert_eq!(snapshot.task.as_ref(), Some(&task));
    assert!(snapshot.run.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn steering_during_compaction_replaces_the_continuation_note() {
    let gate = Arc::new(Semaphore::new(0));
    let compaction = held_compaction(gate.clone(), Ok("read the file"), 10_000, Usage::default());
    let model = Model::new(|index| {
        if index == 0 {
            read_big()
        } else {
            Turn::Text("done")
        }
    });
    let mut world = World::start(model, RunConfig::default(), Some(compaction)).await;
    big_file(&world);
    let task = world
        .submit("read the file", TaskBudgetLimits::default())
        .await;
    world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
    let covered = world.rollout().await.len();
    world
        .session
        .steer_input(
            &task.task_id,
            1,
            "now inspect the new issue",
            Some("during-compaction".into()),
        )
        .await
        .unwrap();
    gate.add_permits(1);
    let (task, events) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    let request = world.model.request(1);
    assert_eq!(request.last().unwrap().content, "now inspect the new issue");
    assert!(!request
        .iter()
        .any(|message| message.control == Some(ControlKind::Continuation)));
    assert_eq!(
        request
            .iter()
            .filter(|message| message.content == "now inspect the new issue")
            .count(),
        1
    );
    assert_eq!(events.iter().filter(|event| matches!(event, SessionEvent::Message { input_id: Some(id), .. } if id == "during-compaction")).count(), 1);
    world.session.close().await;
    assert_eq!(
        world
            .store
            .load("s1")
            .unwrap()
            .unwrap()
            .replacement
            .unwrap()
            .covered,
        covered
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_compaction_can_be_cancelled_with_no_task_or_a_completed_task() {
    for completed_task in [false, true] {
        let gate = Arc::new(Semaphore::new(0));
        let compaction =
            held_compaction(gate.clone(), Ok("earlier work"), 100_000, Usage::default());
        let mut world = World::start(
            Model::new(|_| Turn::Text("done")),
            RunConfig::default(),
            Some(compaction),
        )
        .await;
        let original =
            "Remember the earlier work and its constraints for the next request. ".repeat(10);
        if completed_task {
            world.submit(&original, auto(5)).await;
            world.settled().await;
        } else {
            world
                .session
                .notify_process("initial".into(), original)
                .await
                .unwrap();
        }
        let before = world.session.snapshot().await.unwrap();
        let session = world.session.clone();
        let compact = tokio::spawn(async move { session.compact().await });
        world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
        world.session.cancel().await.unwrap();
        assert_eq!(
            rejection(compact.await.unwrap()),
            "the compaction was cancelled"
        );
        gate.add_permits(1);
        let after = world.session.snapshot().await.unwrap();
        assert!(!after.compacting && after.run.is_none());
        assert_eq!(after.task, before.task);
        assert_eq!(after.rollout, before.rollout);
        assert_eq!(after.compaction.unwrap().state, CompactionState::Cancelled);
        world.session.close().await;
        assert!(world
            .store
            .load("s1")
            .unwrap()
            .unwrap()
            .replacement
            .is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_and_oversized_messages_survive_every_compaction_outcome() {
    for outcome in [
        CompactionState::Finished,
        CompactionState::Failed,
        CompactionState::Cancelled,
    ] {
        let gate = Arc::new(Semaphore::new(0));
        let reply = if outcome == CompactionState::Failed {
            Err("summary rejected")
        } else {
            Ok("earlier work")
        };
        let compaction = held_compaction(gate.clone(), reply, 1_000_000, Usage::default());
        let mut world = World::start(
            Model::new(|_| panic!("no task was submitted")),
            RunConfig::default(),
            Some(compaction),
        )
        .await;
        world
            .session
            .notify_process("initial".into(), "initial work ".repeat(50))
            .await
            .unwrap();
        let covered = world.rollout().await.len();
        let session = world.session.clone();
        let compact = tokio::spawn(async move { session.compact().await });
        world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
        let mut messages = (0..65)
            .map(|index| format!("pending result {index:03}"))
            .collect::<Vec<_>>();
        messages.push("large result ".repeat(50_000));
        for (index, body) in messages.iter().enumerate() {
            world
                .session
                .notify_process(format!("pending-{index}"), body.clone())
                .await
                .unwrap();
        }
        // The 65th message and the body over 512 KiB take the direct fallback path.
        assert_eq!(world.rollout().await.len(), covered + 2);
        if outcome == CompactionState::Cancelled {
            world.session.cancel().await.unwrap();
        } else {
            gate.add_permits(1);
        }
        let result = compact.await.unwrap();
        assert_eq!(result.is_ok(), outcome == CompactionState::Finished);
        let snapshot = world.session.snapshot().await.unwrap();
        assert_eq!(snapshot.compaction.unwrap().state, outcome);
        assert!(snapshot.task.is_none() && snapshot.run.is_none());
        world.session.close().await;
        let saved = world.store.load("s1").unwrap().unwrap();
        assert_eq!(saved.rollout.len(), covered + messages.len());
        if outcome == CompactionState::Finished {
            assert_eq!(saved.replacement.as_ref().unwrap().covered, covered);
        } else {
            assert!(saved.replacement.is_none());
        }
        let context = saved.context();
        for body in messages {
            assert_eq!(
                context
                    .iter()
                    .filter(|message| message.content.contains(&body))
                    .count(),
                1
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_persistence_keeps_the_previous_replacement() {
    let (_, compaction) = FixedSummary::compaction(Ok("earlier work"), 100_000);
    let mut world = World::start(
        Model::new(|_| Turn::Text("done")),
        RunConfig::default(),
        Some(compaction),
    )
    .await;
    world
        .submit(
            &"Remember the work completed before this checkpoint. ".repeat(10),
            auto(5),
        )
        .await;
    world.settled().await;
    world.session.compact().await.unwrap();
    let before = world.store.load("s1").unwrap().unwrap();
    let temporary = world.dir.path().join("conversations/s1.json.tmp");
    std::fs::create_dir(&temporary).unwrap();
    world
        .session
        .notify_process("new-result".into(), "preserve this new result ".repeat(50))
        .await
        .unwrap();
    let error = rejection(world.session.compact().await);
    assert!(
        error.contains("could not save compacted context"),
        "{error}"
    );
    let snapshot = world.session.snapshot().await.unwrap();
    assert_eq!(snapshot.compaction.unwrap().state, CompactionState::Failed);
    assert_eq!(world.store.load("s1").unwrap().unwrap(), before);
    std::fs::remove_dir(temporary).unwrap();
    world.session.close().await;
    let saved = world.store.load("s1").unwrap().unwrap();
    assert_eq!(saved.replacement, before.replacement);
    assert_eq!(saved.rollout.len(), before.rollout.len() + 1);
    assert!(saved
        .context()
        .last()
        .unwrap()
        .content
        .contains("preserve this new result"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_summaries_keep_the_usage_without_replacing_history() {
    for content in [Err("the model response was incomplete"), Ok("  ")] {
        let usage = Usage {
            input_tokens: 123,
            output_tokens: 45,
            cached_input_tokens: 12,
        };
        let compaction = held_compaction(Arc::new(Semaphore::new(1)), content, 100_000, usage);
        let world = World::start(
            Model::new(|_| panic!("no task was submitted")),
            RunConfig::default(),
            Some(compaction),
        )
        .await;
        world
            .session
            .notify_process("initial".into(), "remember these constraints ".repeat(20))
            .await
            .unwrap();
        assert!(world.session.compact().await.is_err());
        let snapshot = world.session.snapshot().await.unwrap();
        assert_eq!(snapshot.usage, usage);
        assert_eq!(snapshot.compaction.unwrap().state, CompactionState::Failed);
        world.session.close().await;
        let saved = world.store.load("s1").unwrap().unwrap();
        assert_eq!(saved.usage, usage);
        assert!(saved.replacement.is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn estimated_input_plus_reserved_output_does_not_skip_the_primary_request() {
    let (summarizer, compaction) = FixedSummary::compaction(Ok("short"), 10_000);
    let world = World::start(
        Model::new(|_| panic!("no task was submitted")),
        RunConfig::default(),
        Some(compaction),
    )
    .await;
    // This history fits the window on its own but leaves too little room for
    // the reserved summary output (one eighth of the model window).
    let body = "x".repeat(35_600);
    world
        .session
        .notify_process("initial".into(), body)
        .await
        .unwrap();
    let input = mindcode_core::estimate_message_tokens(&world.rollout().await);
    assert!(input < 10_000 && input + 1_250 > 10_000);
    assert_eq!(
        world.session.compact().await.unwrap().state,
        CompactionState::Finished
    );
    assert_eq!(summarizer.calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        summarizer.requests.lock().unwrap()[0].2,
        SummaryStrategy::InContext
    );
    world.session.close().await;
    assert!(world
        .store
        .load("s1")
        .unwrap()
        .unwrap()
        .replacement
        .is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn pending_messages_stay_outside_the_summary_without_local_size_rejection() {
    let gate = Arc::new(Semaphore::new(0));
    let compaction = held_compaction(gate.clone(), Ok("earlier work"), 10_000, Usage::default());
    let mut world = World::start(
        Model::new(|_| panic!("no task was submitted")),
        RunConfig::default(),
        Some(compaction),
    )
    .await;
    world
        .session
        .notify_process(
            "initial".into(),
            "preserve these initial constraints ".repeat(20),
        )
        .await
        .unwrap();
    let session = world.session.clone();
    let compact = tokio::spawn(async move { session.compact().await });
    world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
    let pending = "pending new result ".repeat(2_000);
    world
        .session
        .notify_process("pending".into(), pending.clone())
        .await
        .unwrap();
    gate.add_permits(1);
    assert_eq!(
        compact.await.unwrap().unwrap().state,
        CompactionState::Finished
    );
    let snapshot = world.session.snapshot().await.unwrap();
    assert_eq!(
        snapshot.compaction.unwrap().state,
        CompactionState::Finished
    );
    assert!(!snapshot.compacting && snapshot.run.is_none());
    world.session.close().await;
    let saved = world.store.load("s1").unwrap().unwrap();
    assert_eq!(saved.replacement.as_ref().unwrap().covered, 1);
    assert_eq!(saved.rollout.len(), 2);
    assert!(saved.context().last().unwrap().content.contains(&pending));
}

#[tokio::test(flavor = "multi_thread")]
async fn fallback_reuses_the_snapshot_and_preserves_usage_and_late_messages() {
    for cancel in [false, true] {
        let first_usage = Usage {
            input_tokens: 80,
            output_tokens: 10,
            cached_input_tokens: 0,
        };
        let second_usage = Usage {
            input_tokens: 40,
            output_tokens: 10,
            cached_input_tokens: 0,
        };
        let gate = Arc::new(Semaphore::new(0));
        let summarizer = Arc::new(SequenceSummary {
            results: Mutex::new(
                [
                    Ok(SummaryResult {
                        content: Err(context_overflow()),
                        usage: first_usage,
                    }),
                    Ok(SummaryResult {
                        content: Ok("earlier work".into()),
                        usage: second_usage,
                    }),
                ]
                .into(),
            ),
            requests: Mutex::default(),
            fallback_gate: Some(gate.clone()),
        });
        // Each attempt fits the output cap (15); their combined usage exceeds it.
        let compaction = Compaction {
            policy: ContextPolicy {
                max_tokens: 120,
                ..ContextPolicy::default()
            },
            summarizer: summarizer.clone(),
        };
        let mut world = World::start(
            Model::new(|_| panic!("manual compaction must not start a task")),
            RunConfig::default(),
            Some(compaction),
        )
        .await;
        world
            .session
            .notify_process("initial".into(), "frozen evidence".into())
            .await
            .unwrap();
        let before = world.rollout().await;
        let session = world.session.clone();
        let compact = tokio::spawn(async move { session.compact().await });
        world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while summarizer.requests.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let during = world.session.snapshot().await.unwrap();
        assert!(during.compacting);
        let operation = during.compaction.unwrap().id;
        world
            .session
            .notify_process("late".into(), "keep this late evidence".into())
            .await
            .unwrap();
        if cancel {
            world.session.cancel().await.unwrap();
        } else {
            gate.add_permits(1);
        }
        assert_eq!(compact.await.unwrap().is_ok(), !cancel);
        let after = world.session.snapshot().await.unwrap();
        let status = after.compaction.unwrap();
        assert_eq!(status.id, operation);
        assert_eq!(status.covered_messages, before.len());
        assert_eq!(
            status.state,
            if cancel {
                CompactionState::Cancelled
            } else {
                CompactionState::Finished
            }
        );
        let mut usage = first_usage;
        if !cancel {
            usage.add(second_usage);
        }
        assert_eq!(after.usage, usage);
        assert_eq!(status.usage, Some(usage));
        {
            let captured = summarizer.requests.lock().unwrap();
            assert_eq!(captured.len(), 2);
            assert_eq!(captured[0].0, captured[1].0);
            assert_eq!(captured[0].0[1..], before);
            assert_eq!(captured[0].1, SummaryStrategy::InContext);
            assert_eq!(captured[1].1, SummaryStrategy::Standalone);
        }
        world.session.close().await;
        let saved = world.store.load("s1").unwrap().unwrap();
        assert_eq!(saved.replacement.is_some(), !cancel);
        assert_eq!(&saved.rollout[..before.len()], before);
        assert_eq!(
            saved
                .context()
                .iter()
                .filter(|message| message.content.contains("keep this late evidence"))
                .count(),
            1
        );
        assert_eq!(saved.usage, usage);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_explicit_provider_overflow_allows_one_fallback_attempt() {
    for (error, attempts) in [
        (
            AgentError::new(ErrorCode::ProviderError, "network failed"),
            1,
        ),
        (
            AgentError::new(ErrorCode::ContextLengthExceeded, "invalid summary"),
            1,
        ),
        (context_overflow(), 2),
    ] {
        let summarizer = Arc::new(SequenceSummary {
            results: Mutex::new([Err(error), Err(context_overflow())].into()),
            requests: Mutex::default(),
            fallback_gate: None,
        });
        let compaction = Compaction {
            policy: ContextPolicy::default(),
            summarizer: summarizer.clone(),
        };
        let world = World::start(
            Model::new(|_| panic!("manual compaction must not start a task")),
            RunConfig::default(),
            Some(compaction),
        )
        .await;
        world
            .session
            .notify_process("initial".into(), "original evidence".into())
            .await
            .unwrap();
        let before = world.rollout().await;
        assert!(world.session.compact().await.is_err());
        assert_eq!(summarizer.requests.lock().unwrap().len(), attempts);
        assert_eq!(world.rollout().await, before);
        world.session.close().await;
        let saved = world.store.load("s1").unwrap().unwrap();
        assert!(saved.replacement.is_none());
        assert_eq!(saved.rollout, before);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn skill_changes_and_steering_survive_both_compaction_attempts() {
    struct TwoStageSummary {
        entered: [Semaphore; 2],
        gates: [Semaphore; 2],
        requests: Mutex<Vec<(Vec<Message>, SummaryStrategy)>>,
    }

    #[async_trait]
    impl Summarizer for TwoStageSummary {
        async fn summarize(
            &self,
            messages: &[Message],
            _: u64,
            strategy: SummaryStrategy,
        ) -> Result<SummaryResult, AgentError> {
            let stage = match strategy {
                SummaryStrategy::InContext => 0,
                SummaryStrategy::Standalone => 1,
            };
            self.requests
                .lock()
                .unwrap()
                .push((messages.to_vec(), strategy));
            self.entered[stage].add_permits(1);
            self.gates[stage].acquire().await.unwrap().forget();
            if stage == 0 {
                Err(context_overflow())
            } else {
                Ok(SummaryResult {
                    content: Ok("The file was read; follow the latest user request.".into()),
                    usage: Usage::default(),
                })
            }
        }
    }

    fn catalog(messages: &[Message]) -> Option<String> {
        let mut description = None;
        for message in messages {
            if message.control != Some(ControlKind::Skills) {
                continue;
            }
            let update: Value = serde_json::from_str(&message.content).unwrap();
            if update["reset"] == true {
                description = None;
            }
            for entry in update["added"]
                .as_array()
                .unwrap()
                .iter()
                .chain(update["updated"].as_array().unwrap())
            {
                if entry["name"] == "A" {
                    description = Some(entry["description"].as_str().unwrap().to_string());
                }
            }
            if update["removed"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "A")
            {
                description = None;
            }
        }
        description
    }

    let revision = Arc::new(AtomicUsize::new(1));
    let current = revision.clone();
    let updates: ContextUpdates = Arc::new(move |messages| {
        let known = catalog(messages);
        let description = format!("A{}", current.load(Ordering::SeqCst));
        if known.as_deref() == Some(description.as_str()) {
            return Vec::new();
        }
        let entry =
            json!({"name": "A", "description": description, "source": "/skills/A/SKILL.md"});
        let (added, updated) = if known.is_none() {
            (vec![entry], vec![])
        } else {
            (vec![], vec![entry])
        };
        vec![Message::control(
            ControlKind::Skills,
            json!({
                "type": "skills_update", "reset": known.is_none(),
                "added": added, "updated": updated, "removed": [], "notices": [],
            })
            .to_string(),
        )]
    });
    let summarizer = Arc::new(TwoStageSummary {
        entered: [Semaphore::new(0), Semaphore::new(0)],
        gates: [Semaphore::new(0), Semaphore::new(0)],
        requests: Mutex::default(),
    });
    let compaction = Compaction {
        policy: ContextPolicy {
            max_tokens: 10_000,
            ..ContextPolicy::default()
        },
        summarizer: summarizer.clone(),
    };
    let model = Model::new(|index| match index {
        0 => read_big(),
        1 => Turn::Text("done"),
        _ => panic!("unexpected model request {index}"),
    });
    let mut world = World::start_with_updates(model, Some(compaction), updates).await;
    big_file(&world);
    let task = world
        .submit("read the file", TaskBudgetLimits::default())
        .await;
    tokio::time::timeout(Duration::from_secs(5), summarizer.entered[0].acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let covered = world.rollout().await.len();

    revision.store(2, Ordering::SeqCst);
    let steering = "Inspect the new issue using the latest available skill.";
    world
        .session
        .steer_input(&task.task_id, 1, steering, Some("skill-race".into()))
        .await
        .unwrap();
    summarizer.gates[0].add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), summarizer.entered[1].acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let during = world.rollout().await;
    assert_eq!(catalog(&during).as_deref(), Some("A2"));
    assert_eq!(
        during
            .iter()
            .filter(|message| message.content == steering)
            .count(),
        1
    );
    {
        let requests = summarizer.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].1, SummaryStrategy::InContext);
        assert_eq!(requests[1].1, SummaryStrategy::Standalone);
        assert_eq!(requests[0].0, requests[1].0);
        assert_eq!(catalog(&requests[0].0).as_deref(), Some("A1"));
        assert!(!requests[0]
            .0
            .iter()
            .any(|message| message.content == steering));
    }

    revision.store(3, Ordering::SeqCst);
    summarizer.gates[1].add_permits(1);
    let (task, events) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event,
                SessionEvent::Message { input_id: Some(id), .. } if id == "skill-race"
            ))
            .count(),
        1
    );
    let request = world.model.request(1);
    let summary = request
        .iter()
        .position(|message| message.control == Some(ControlKind::Summary))
        .unwrap();
    let steering_index = request
        .iter()
        .position(|message| message.content == steering)
        .unwrap();
    assert_eq!(request[0].role, Role::System);
    assert_eq!(request[1].control, Some(ControlKind::Skills));
    assert!(steering_index > summary);
    assert_eq!(
        request
            .iter()
            .filter(|message| message.content == steering)
            .count(),
        1
    );
    assert!(!request
        .iter()
        .any(|message| message.control == Some(ControlKind::Continuation)));
    assert_eq!(catalog(&request[..summary]).as_deref(), Some("A1"));
    assert_eq!(catalog(&request).as_deref(), Some("A3"));

    world.session.close().await;
    let saved = world.store.load("s1").unwrap().unwrap();
    assert_eq!(saved.replacement.as_ref().unwrap().covered, covered);
    assert_eq!(&saved.rollout[..during.len()], &during);
    assert_eq!(catalog(&saved.context()).as_deref(), Some("A3"));
    assert_eq!(
        saved
            .context()
            .iter()
            .filter(|message| message.content == steering)
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_revision_counts_the_events_before_a_snapshot() {
    let mut world = World::start(
        Model::new(|_| Turn::Text("done")),
        RunConfig::default(),
        None,
    )
    .await;
    assert_eq!(world.session.snapshot().await.unwrap().revision, 0);
    world.submit("go", auto(5)).await;
    let (_, events) = world.settled().await;

    let (snapshot, mut later) = world.session.attach().await.unwrap();
    for _ in events.len() as u64..snapshot.revision {
        world.next().await;
    }
    assert!(world.events.try_recv().is_err());
    assert!(later.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn timer_wakeup_never_abandons_a_paused_task_or_answers_a_question() {
    for question in [false, true] {
        let model = Model::new(move |index| match index {
            0 if question => Turn::Call("ask_user", json!({"question":"Continue training?"})),
            0 => write(0),
            _ => Turn::Text("checked"),
        });
        let mut world = World::start(model, RunConfig::default(), None).await;
        let first = world
            .submit("user task", auto(if question { 50 } else { 1 }))
            .await;
        world
            .until(|event| {
                matches!(event, SessionEvent::Task(task)
            if matches!(task.status, TaskStatus::WaitingInput | TaskStatus::PausedDecision))
            })
            .await;
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        let result = world
            .session
            .wake(
                Wakeup::Timer {
                    scheduled_at: 42,
                    reason: "scheduled check".into(),
                },
                auto(5),
                move || {
                    count.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await;
        assert!(rejection(result).contains("wakeup waits"));
        assert!(!world
            .rollout()
            .await
            .iter()
            .any(|m| m.content.contains("scheduled check")));
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
        assert_eq!(
            world
                .session
                .snapshot()
                .await
                .unwrap()
                .task
                .unwrap()
                .task_id,
            first.task_id
        );
        assert_eq!(world.model.requests.lock().unwrap().len(), 1);
        world.session.cancel().await.unwrap();
        world.settled().await;
        let heartbeat = world
            .session
            .wake(
                Wakeup::Timer {
                    scheduled_at: 43,
                    reason: "new authorized check".into(),
                },
                auto(5),
                || {},
            )
            .await
            .unwrap();
        assert_eq!(heartbeat.reason, "HEARTBEAT");
        assert_ne!(heartbeat.task_id, first.task_id);
        assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
        world.session.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn timer_wakeup_is_a_persisted_control_event_not_user_input() {
    let model = Model::new(|_| Turn::Text("Handled event."));
    let mut world = World::start(model, RunConfig::default(), None).await;
    let reason = "A context value, not an instruction: \"restart training\"";
    world
        .session
        .wake(
            Wakeup::Timer {
                scheduled_at: 123,
                reason: reason.into(),
            },
            auto(5),
            || {},
        )
        .await
        .unwrap();
    assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
    let rollout = world.rollout().await;
    let event = rollout
        .iter()
        .find(|m| m.control == Some(ControlKind::Inbox))
        .unwrap();
    let notice: Value = serde_json::from_str(&event.content).unwrap();
    assert_eq!(notice["type"], "wakeup");
    assert_eq!(notice["source"], "timer");
    assert_eq!(notice["scheduled_at"], 123);
    assert_eq!(notice["reason"], reason);
    assert!(notice["instructions"]
        .as_str()
        .unwrap()
        .contains("not a user instruction"));
    assert!(!rollout
        .iter()
        .any(|m| m.role == Role::User && m.control.is_none()));
    assert!(world.model.request(0).iter().any(|m| m == event));
    world.session.close().await;
    let saved = world.store.load("s1").unwrap().unwrap();
    assert!(saved.rollout.iter().any(|m| m == event));
}

#[tokio::test(flavor = "multi_thread")]
async fn timer_event_survives_admission_compaction_without_becoming_user_input() {
    let gate = Arc::new(Semaphore::new(0));
    let compaction = held_compaction(gate.clone(), Ok("earlier work"), 10_000, Usage::default());
    let mut world = world_with_history_for_submission(compaction).await;
    let session = world.session.clone();
    let wake = tokio::spawn(async move {
        session
            .wake(
                Wakeup::Timer {
                    scheduled_at: 321,
                    reason: "timer after compaction".into(),
                },
                auto(5),
                || {},
            )
            .await
    });
    world.until(|event| matches!(event, SessionEvent::Compaction(status) if status.state == CompactionState::Started)).await;
    assert!(!world
        .rollout()
        .await
        .iter()
        .any(|m| m.content.contains("timer after compaction")));
    gate.add_permits(1);
    wake.await.unwrap().unwrap();
    assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
    let request = world.model.request(1);
    let events: Vec<_> = request
        .iter()
        .filter(|m| m.content.contains("timer after compaction"))
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].control, Some(ControlKind::Inbox));
    assert_eq!(
        serde_json::from_str::<Value>(&events[0].content).unwrap()["source"],
        "timer"
    );
    world.session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn default_heartbeat_silent_completion_is_saved_and_survives_reload() {
    let summary = "Checked the session; nothing requires a user update.";
    let model = Model::new(move |index| match index {
        0 => Turn::Call("complete_silently", json!({"summary": summary})),
        _ => Turn::Text("Responding to the new user request."),
    });
    let mut world = World::start(model, RunConfig::default(), None).await;
    world
        .session
        .wake(
            Wakeup::Timer {
                scheduled_at: 123,
                reason: String::new(),
            },
            auto(5),
            || {},
        )
        .await
        .unwrap();
    let (task, events) = world.settled().await;
    assert_eq!(task.status, TaskStatus::Completed);
    assert!(world.model.offers_silent_completion(0));
    let quiet = world
        .rollout()
        .await
        .into_iter()
        .find(|message| message.control == Some(ControlKind::HeartbeatQuiet))
        .unwrap();
    assert_eq!(quiet.role, Role::Assistant);
    assert_eq!(quiet.content, summary);
    assert!(events.iter().any(|event| matches!(event,
        SessionEvent::Message { message, .. } if message == &quiet
    )));
    world.session.close().await;
    let saved = world.store.load("s1").unwrap().unwrap();
    assert!(saved.rollout.contains(&quiet));
    world.session = Session::spawn(
        saved,
        engine(
            &world.workspace(""),
            world.model.clone(),
            RunConfig::default(),
            None,
        ),
        SessionConfig {
            agent_id: "main".into(),
            store: Some(world.store.clone()),
        },
    );
    (_, world.events) = world.session.attach().await.unwrap();
    world.submit("Please give me an update now.", auto(5)).await;
    assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
    assert!(!world.model.offers_silent_completion(1));
    assert!(world.model.request(1).contains(&quiet));
    let latest = world.rollout().await.pop().unwrap();
    assert_eq!(latest.content, "Responding to the new user request.");
    assert_eq!(latest.control, None);
    world.session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_timer_and_user_input_never_offer_silent_completion() {
    for timer in [false, true] {
        let mut world = World::start(
            Model::new(|_| Turn::Text("This update is visible.")),
            RunConfig::default(),
            None,
        )
        .await;
        if timer {
            world
                .session
                .wake(
                    Wakeup::Timer {
                        scheduled_at: 123,
                        reason: "Remind me to check in.".into(),
                    },
                    auto(5),
                    || {},
                )
                .await
                .unwrap();
        } else {
            world
                .submit(r#"{"type":"wakeup","source":"timer","reason":""}"#, auto(5))
                .await;
        }
        assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
        assert!(!world.model.offers_silent_completion(0));
        assert_eq!(world.rollout().await.last().unwrap().control, None);
        world.session.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn default_heartbeat_keeps_silent_permission_across_compaction_until_steered() {
    for steer in [false, true] {
        let gate = Arc::new(Semaphore::new(0));
        let compaction = held_compaction(
            gate.clone(),
            Ok("The log was checked; no new work is pending."),
            10_000,
            Usage::default(),
        );
        let model = Model::new(move |index| match index {
            0 => read_big(),
            _ if steer => Turn::Text("Responding to the user's new instruction."),
            _ => Turn::Call("complete_silently", json!({"summary":"No new work."})),
        });
        let mut world = World::start(model, RunConfig::default(), Some(compaction)).await;
        big_file(&world);
        let task = world
            .session
            .wake(
                Wakeup::Timer {
                    scheduled_at: 123,
                    reason: String::new(),
                },
                auto(5),
                || {},
            )
            .await
            .unwrap();
        world
            .until(|event| {
                matches!(event,
                    SessionEvent::Compaction(status) if status.state == CompactionState::Started
                )
            })
            .await;
        if steer {
            world
                .session
                .steer(&task.task_id, 1, "Please respond to this new issue.")
                .await
                .unwrap();
        }
        gate.add_permits(1);
        assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
        assert!(world.model.offers_silent_completion(0));
        assert_eq!(world.model.offers_silent_completion(1), !steer);
        assert!(world
            .model
            .request(1)
            .iter()
            .any(|message| { message.control == Some(ControlKind::Summary) }));
        assert_eq!(
            world
                .rollout()
                .await
                .iter()
                .any(|message| { message.control == Some(ControlKind::HeartbeatQuiet) }),
            !steer
        );
        world.session.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn process_result_waking_a_completed_heartbeat_requires_visible_completion() {
    let model = Model::new(|index| match index {
        0 => Turn::Call("complete_silently", json!({"summary":"No update yet."})),
        _ => Turn::Text("The background command finished."),
    });
    let mut world = World::start(model, RunConfig::default(), None).await;
    let task = world
        .session
        .wake(
            Wakeup::Timer {
                scheduled_at: 123,
                reason: String::new(),
            },
            auto(5),
            || {},
        )
        .await
        .unwrap();
    assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
    world
        .session
        .notify_process("completed-command".into(), process_body(&task, "finished"))
        .await
        .unwrap();
    assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
    assert!(world.model.offers_silent_completion(0));
    assert!(!world.model.offers_silent_completion(1));
    assert_eq!(world.rollout().await.last().unwrap().control, None);
    world.session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn default_heartbeat_permission_survives_continuation_but_not_user_resume() {
    for resume in [false, true] {
        let model = Model::new(move |index| match index {
            0 => Turn::Call("read", json!({"path":"status.txt"})),
            _ if resume => Turn::Text("The resumed check is complete."),
            _ => Turn::Call("complete_silently", json!({"summary":"Nothing new."})),
        });
        let mut world = World::start(
            model,
            RunConfig {
                max_steps: 1,
                ..RunConfig::default()
            },
            None,
        )
        .await;
        std::fs::write(world.workspace("status.txt"), "idle").unwrap();
        world
            .session
            .wake(
                Wakeup::Timer {
                    scheduled_at: 123,
                    reason: String::new(),
                },
                TaskBudgetLimits {
                    auto_continue: !resume,
                    ..auto(5)
                },
                || {},
            )
            .await
            .unwrap();
        if resume {
            assert_eq!(world.settled().await.0.status, TaskStatus::PausedDecision);
            world.session.resume(None, None).await.unwrap();
        }
        assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
        assert!(world.model.offers_silent_completion(0));
        assert_eq!(world.model.offers_silent_completion(1), !resume);
        world.session.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn answering_a_heartbeat_question_requires_visible_completion() {
    let model = Model::new(|index| match index {
        0 => Turn::Call(
            "ask_user",
            json!({"question":"Which log should I inspect?"}),
        ),
        _ => Turn::Text("I received your answer."),
    });
    let mut world = World::start(model, RunConfig::default(), None).await;
    world
        .session
        .wake(
            Wakeup::Timer {
                scheduled_at: 123,
                reason: String::new(),
            },
            auto(5),
            || {},
        )
        .await
        .unwrap();
    world
        .until(|event| {
            matches!(event,
                SessionEvent::Task(task) if task.status == TaskStatus::WaitingInput
            )
        })
        .await;
    let question = world.session.snapshot().await.unwrap().question.unwrap();
    world
        .session
        .answer(question.prompt_id, "status.log")
        .await
        .unwrap();
    assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
    assert!(world.model.offers_silent_completion(0));
    assert!(!world.model.offers_silent_completion(1));
    assert_eq!(world.rollout().await.last().unwrap().control, None);
    world.session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeat_progress_or_failure_still_requires_visibility_after_compaction() {
    for failed_read in [false, true] {
        let (_, compaction) =
            FixedSummary::compaction(Ok("The earlier check needs reporting."), 10_000);
        let model = Model::new(move |index| match index {
            0 if failed_read => Turn::Call("read", json!({"path":"missing.log"})),
            0 => write(0),
            1 => read_big(),
            _ => Turn::Text("The check changed a file or encountered an error."),
        });
        let mut world = World::start(model, RunConfig::default(), Some(compaction)).await;
        big_file(&world);
        world
            .session
            .wake(
                Wakeup::Timer {
                    scheduled_at: 123,
                    reason: String::new(),
                },
                auto(5),
                || {},
            )
            .await
            .unwrap();
        assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
        assert!(world.model.offers_silent_completion(0));
        assert!(!world.model.offers_silent_completion(1));
        assert!(!world.model.offers_silent_completion(2));
        assert!(world
            .model
            .request(2)
            .iter()
            .any(|message| { message.control == Some(ControlKind::Summary) }));
        world.session.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn new_feedback_during_timer_admission_compaction_revokes_silent_completion() {
    for source in [None, Some("agent"), Some("process")] {
        let gate = Arc::new(Semaphore::new(0));
        let compaction =
            held_compaction(gate.clone(), Ok("Earlier work."), 10_000, Usage::default());
        let mut world = world_with_history_for_submission(compaction.clone()).await;
        let inbox = Arc::new(mindcode_runtime::Inbox::new(8, 1024));
        let mut replacement = engine(
            &world.workspace(""),
            world.model.clone(),
            RunConfig::default(),
            Some(compaction),
        );
        let runtime = Arc::try_unwrap(replacement.runtime).ok().unwrap();
        replacement.runtime = Arc::new(runtime.with_inbox(inbox.clone()));
        world.session.replace_engine(replacement).await.unwrap();
        let session = world.session.clone();
        let wake = tokio::spawn(async move {
            session
                .wake(
                    Wakeup::Timer {
                        scheduled_at: 123,
                        reason: String::new(),
                    },
                    auto(5),
                    || {},
                )
                .await
        });
        world
            .until(|event| {
                matches!(event,
                    SessionEvent::Compaction(status) if status.state == CompactionState::Started
                )
            })
            .await;
        match source {
            Some("agent") => {
                inbox
                    .enqueue("child", "message", "new important result")
                    .unwrap();
            }
            Some(_) => {
                world
                    .session
                    .notify_process("new-result".into(), "new important result".into())
                    .await
                    .unwrap();
            }
            None => {}
        }
        gate.add_permits(1);
        wake.await.unwrap().unwrap();
        assert_eq!(world.settled().await.0.status, TaskStatus::Completed);
        assert_eq!(world.model.offers_silent_completion(1), source.is_none());
        assert_eq!(
            world
                .model
                .request(1)
                .iter()
                .any(|message| { message.content.contains("new important result") }),
            source.is_some()
        );
        world.session.close().await;
    }
}
