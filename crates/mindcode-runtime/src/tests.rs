use crate::*;
use async_trait::async_trait;
use mindcode_core::{
    AcceptanceCriterion, ActionBatch, ActionContext, ActionExecutor, ActionRequest, ActionTimeout,
    AgentDecision, AgentError, AgentEvent, AgentState, BoundaryReason, CompletionClaim,
    ControlKind, Decision, ErrorCode, EventKind, ExecOutcome, ExecutionPermit, ExecutionStatus,
    Message, PreparedAction, QuestionOption, ReasonRequest, Reasoner, Risk, Role, RunOutcome,
    RunResult, Usage,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

enum Turn {
    Decide(AgentDecision),
    Say(&'static str, AgentDecision),
    Fail(AgentError),
    Hang,
}

struct Script<F>(F);

#[async_trait]
impl<F: Fn(u32) -> Turn + Send + Sync> Reasoner for Script<F> {
    async fn decide(&self, request: ReasonRequest<'_>) -> Result<AgentDecision, AgentError> {
        match (self.0)(request.step) {
            Turn::Decide(decision) => Ok(decision),
            Turn::Say(text, decision) => {
                (request.on_text)(text);
                Ok(decision)
            }
            Turn::Fail(error) => Err(error),
            Turn::Hang => std::future::pending().await,
        }
    }
}

fn done(text: &str) -> Turn {
    Turn::Decide(AgentDecision::complete(text))
}

fn claim(text: &str, evidence: &[(&str, &str)]) -> Turn {
    let criterion_evidence: BTreeMap<String, Vec<String>> = evidence
        .iter()
        .map(|(criterion, id)| (criterion.to_string(), vec![id.to_string()]))
        .collect();
    Turn::Decide(AgentDecision::new(Decision::Complete {
        final_answer: text.into(),
        claim: CompletionClaim {
            summary: text.into(),
            criterion_evidence,
        },
    }))
}

fn ask(question: &str) -> Turn {
    Turn::Decide(AgentDecision::new(Decision::AskUser {
        question: question.into(),
        options: Vec::new(),
    }))
}

fn act(batch_id: &str, actions: &[(&str, &str, Value)]) -> Turn {
    let actions = actions
        .iter()
        .map(|(id, name, arguments)| ActionRequest {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.clone(),
            concurrency_key: None,
        })
        .collect();
    let mut decision = AgentDecision::new(Decision::Actions {
        batch: ActionBatch {
            id: batch_id.into(),
            actions,
        },
    });
    decision.usage = Usage {
        input_tokens: 10,
        output_tokens: 2,
        cached_input_tokens: 0,
    };
    Turn::Decide(decision)
}

/// `read` and `write` echo their arguments, optionally after `sleep_ms`;
/// `timed` declares its own deadline and `unbounded` waits without an action
/// deadline; anything else fails preparation.
#[derive(Default)]
struct Tools {
    log: Mutex<Vec<String>>,
    running: AtomicUsize,
    peak: AtomicUsize,
}

impl Tools {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

#[async_trait]
impl ActionExecutor for Tools {
    fn prepare(
        &self,
        _: &ActionContext,
        action: &ActionRequest,
    ) -> Result<PreparedAction, AgentError> {
        let (risk, timeout) = match action.name.as_str() {
            "read" => (Risk::ReadOnly, ActionTimeout::Default),
            "write" => (Risk::Write, ActionTimeout::Default),
            "unbounded" => (Risk::ReadOnly, ActionTimeout::Unlimited),
            "timed" => (
                Risk::ReadOnly,
                ActionTimeout::After(Duration::from_secs(600)),
            ),
            other => {
                return Err(AgentError::recoverable(
                    ErrorCode::ActionUnsupported,
                    format!("unknown tool {other}"),
                ))
            }
        };
        Ok(PreparedAction {
            action: action.clone(),
            risk,
            file_intent: None,
            requires_confirmation: false,
            timeout,
        })
    }

    async fn execute(
        &self,
        ctx: &ActionContext,
        prepared: &PreparedAction,
        permit: ExecutionPermit,
    ) -> ExecOutcome {
        let action = &prepared.action;
        assert!(permit.covers(&ctx.run_id, &action.id));
        self.log
            .lock()
            .unwrap()
            .push(format!("start:{}", action.id));
        let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(running, Ordering::SeqCst);
        if let Some(ms) = action.arguments["sleep_ms"].as_u64() {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        self.running.fetch_sub(1, Ordering::SeqCst);
        self.log.lock().unwrap().push(format!("end:{}", action.id));
        ExecOutcome::ok(json!({"echo": action.arguments}))
    }
}

fn runtime_with(
    config: RunConfig,
    permissions: PermissionController,
    script: impl Fn(u32) -> Turn + Send + Sync + 'static,
) -> (Runtime, Arc<Tools>) {
    let tools = Arc::new(Tools::default());
    let runtime = Runtime::new(
        config,
        Arc::new(Script(script)),
        tools.clone(),
        Arc::new(permissions),
    )
    .unwrap();
    (runtime, tools)
}

fn runtime(
    config: RunConfig,
    script: impl Fn(u32) -> Turn + Send + Sync + 'static,
) -> (Runtime, Arc<Tools>) {
    let permissions =
        PermissionController::new(PermissionConfig::new(ApprovalMode::FullAccept), None);
    runtime_with(config, permissions, script)
}

fn unlimited() -> RunConfig {
    RunConfig {
        max_steps: 20,
        max_tool_calls: None,
        step_timeout: None,
        total_timeout: None,
        max_parallel_actions: 4,
        action_timeout: None,
        batch_timeout: None,
    }
}

fn input() -> RunInput {
    RunInput::new(vec![Message::system("sys"), Message::user("do it")])
}

type Events = Arc<Mutex<Vec<AgentEvent>>>;

fn recording(hooks: Arc<dyn RunHooks>) -> (RunControl, RunRemote, Events) {
    let events: Events = Arc::default();
    let sink = events.clone();
    let (control, remote) = RunControl::new(
        Arc::new(move |event| sink.lock().unwrap().push(event)),
        hooks,
    );
    (control, remote, events)
}

async fn run(runtime: &Runtime, input: RunInput) -> (RunResult, Vec<AgentEvent>) {
    let (control, _remote, events) = recording(Arc::new(NoHooks));
    let result = runtime.run(input, control).await;
    let events = events.lock().unwrap().clone();
    (result, events)
}

fn names(events: &[AgentEvent]) -> Vec<&'static str> {
    events.iter().map(|e| e.kind.name()).collect()
}

fn statuses(result: &RunResult) -> Vec<ExecutionStatus> {
    result
        .observation_batches
        .iter()
        .flat_map(|b| &b.observations)
        .map(|o| o.status)
        .collect()
}

fn tool_body(message: &Message) -> Value {
    assert_eq!(message.role, Role::Tool);
    serde_json::from_str(&message.content).unwrap()
}

#[tokio::test]
async fn quiet_heartbeat_retains_checks_and_reply_without_streaming_them() {
    let (runtime, tools) = runtime(unlimited(), |step| match step {
        1 => act(
            "check",
            &[("read-log", "read", json!({"path":"train.log"}))],
        ),
        _ => Turn::Say(
            "Checked the latest log.",
            AgentDecision::new(Decision::CompleteSilently {
                summary: "No new progress or errors.".into(),
            }),
        ),
    });
    let mut input = input();
    input.allow_silent_completion = true;
    let (result, events) = run(&runtime, input).await;
    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(
        result.final_answer.as_deref(),
        Some("No new progress or errors.")
    );
    assert_eq!(tools.log(), ["start:read-log", "end:read-log"]);
    let reply = result.messages.last().unwrap();
    assert_eq!(reply.role, Role::Assistant);
    assert_eq!(reply.control, Some(ControlKind::HeartbeatQuiet));
    assert_eq!(
        reply.content,
        "Checked the latest log.\n\nNo new progress or errors."
    );
    assert!(!events
        .iter()
        .any(|event| matches!(event.kind, EventKind::TextDelta { .. })));
    assert!(events.iter().any(|event| matches!(&event.kind,
        EventKind::MessageAppended { message } if message == reply)));
    assert!(events.iter().any(|event| matches!(&event.kind,
        EventKind::DecisionCreated { decision, .. } if decision == "complete_silently")));
    assert!(events
        .iter()
        .any(|event| matches!(event.kind, EventKind::ObservationCreated { .. })));
}

#[tokio::test]
async fn quiet_completion_requires_host_permission_and_a_record() {
    for (allowed, summary, criteria) in [
        (false, "No work", false),
        (true, "   ", false),
        (true, "No work", true),
    ] {
        let (runtime, _) = runtime(unlimited(), move |_| {
            Turn::Say(
                "Partial reply before rejection",
                AgentDecision::new(Decision::CompleteSilently {
                    summary: summary.into(),
                }),
            )
        });
        let mut input = input();
        input.allow_silent_completion = allowed;
        if criteria {
            input.criteria.push(AcceptanceCriterion {
                id: "required".into(),
                description: "Must report evidence".into(),
                required: true,
            });
        }
        let (result, events) = run(&runtime, input).await;
        assert_eq!(result.outcome, RunOutcome::Error);
        assert_eq!(result.error.unwrap().code, ErrorCode::InvalidDecision);
        assert!(events.iter().any(|event| matches!(&event.kind,
            EventKind::TextDelta { delta } if delta == "Partial reply before rejection")));
        assert!(!result
            .messages
            .iter()
            .any(|message| message.control == Some(ControlKind::HeartbeatQuiet)));
    }
}

#[tokio::test]
async fn cancelled_heartbeat_retains_buffered_model_text() {
    struct Streaming(Arc<tokio::sync::Notify>);
    #[async_trait]
    impl Reasoner for Streaming {
        async fn decide(&self, request: ReasonRequest<'_>) -> Result<AgentDecision, AgentError> {
            assert!(request.allow_silent_completion);
            (request.on_text)("Partial check before cancellation");
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let streamed = Arc::new(tokio::sync::Notify::new());
    let (mut runtime, _) = runtime(unlimited(), |_| Turn::Hang);
    runtime.reasoner = Arc::new(Streaming(streamed.clone()));
    let mut input = input();
    input.allow_silent_completion = true;
    let (control, remote, events) = recording(Arc::new(NoHooks));
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        let (result, _) = tokio::join!(runtime.run(input, control), async {
            streamed.notified().await;
            remote.cancel();
        });
        result
    })
    .await
    .unwrap();
    assert_eq!(result.outcome, RunOutcome::Cancelled);
    let reply = result.messages.last().unwrap();
    assert_eq!(reply.content, "Partial check before cancellation");
    assert_eq!(reply.control, None);
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(&event.kind,
        EventKind::MessageAppended { message } if message == reply)));
}

#[tokio::test]
async fn cancelling_a_quiet_completion_gate_preserves_the_model_record() {
    struct WaitingGate(Arc<tokio::sync::Notify>);
    #[async_trait]
    impl mindcode_core::CompletionGate for WaitingGate {
        async fn validate(
            &self,
            _: mindcode_core::GateContext<'_>,
            _: &CompletionClaim,
        ) -> Result<(), Vec<String>> {
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let waiting = Arc::new(tokio::sync::Notify::new());
    let (runtime, _) = runtime(unlimited(), |_| {
        Turn::Say(
            "Checked the log.",
            AgentDecision::new(Decision::CompleteSilently {
                summary: "No changes to report.".into(),
            }),
        )
    });
    let runtime = runtime.with_gate(Arc::new(WaitingGate(waiting.clone())));
    let mut input = input();
    input.allow_silent_completion = true;
    let (control, remote, events) = recording(Arc::new(NoHooks));
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        let (result, _) = tokio::join!(runtime.run(input, control), async {
            waiting.notified().await;
            remote.cancel();
        });
        result
    })
    .await
    .unwrap();
    assert_eq!(result.outcome, RunOutcome::Cancelled);
    assert_eq!(result.messages.len(), 1);
    assert_eq!(
        result.messages[0].content,
        "Checked the log.\n\nNo changes to report."
    );
    assert_eq!(
        result.messages[0].control,
        Some(ControlKind::HeartbeatQuiet)
    );
    let events = events.lock().unwrap();
    assert!(!events.iter().any(|event| matches!(
        event.kind,
        EventKind::TextDelta { .. } | EventKind::CompletionAccepted { .. }
    )));
    assert!(events.iter().any(|event| matches!(&event.kind,
        EventKind::MessageAppended { message } if message == &result.messages[0])));
}

#[tokio::test]
async fn inbox_arriving_during_the_gate_prevents_a_quiet_finish() {
    struct NewsDuringGate(Arc<Inbox>, AtomicBool);
    #[async_trait]
    impl mindcode_core::CompletionGate for NewsDuringGate {
        async fn validate(
            &self,
            _: mindcode_core::GateContext<'_>,
            _: &CompletionClaim,
        ) -> Result<(), Vec<String>> {
            if !self.1.swap(true, Ordering::SeqCst) {
                self.0
                    .enqueue("child", "task_completed", "Ready now")
                    .unwrap();
            }
            Ok(())
        }
    }
    let inbox = Arc::new(Inbox::new(8, 1024));
    let (runtime, _) = runtime(unlimited(), |step| match step {
        1 => Turn::Decide(AgentDecision::new(Decision::CompleteSilently {
            summary: "No result at decision time".into(),
        })),
        _ => done("A new result arrived."),
    });
    let runtime = runtime
        .with_inbox(inbox.clone())
        .with_gate(Arc::new(NewsDuringGate(inbox, AtomicBool::new(false))));
    let mut input = input();
    input.allow_silent_completion = true;
    let (result, _) = run(&runtime, input).await;
    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(result.steps, 2);
    assert_eq!(
        result.final_answer.as_deref(),
        Some("A new result arrived.")
    );
    assert_eq!(result.messages.last().unwrap().control, None);
}

#[tokio::test]
async fn default_heartbeat_text_remains_visible_without_an_explicit_quiet_decision() {
    let (runtime, _) = runtime(unlimited(), |_| {
        Turn::Say(
            "No pending work.",
            AgentDecision::complete("No pending work."),
        )
    });
    let mut input = input();
    input.allow_silent_completion = true;
    let (result, events) = run(&runtime, input).await;
    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(result.messages.last().unwrap().control, None);
    assert!(events.iter().any(|event| matches!(&event.kind,
        EventKind::TextDelta { delta } if delta == "No pending work.")));
}

#[tokio::test]
async fn writes_and_failed_checks_cannot_end_quietly() {
    for tool in ["write", "unknown"] {
        let (runtime, _) = runtime(unlimited(), move |step| match step {
            1 => act("check", &[("call", tool, json!({}))]),
            _ => Turn::Decide(AgentDecision::new(Decision::CompleteSilently {
                summary: "Should be reported".into(),
            })),
        });
        let mut input = input();
        input.allow_silent_completion = true;
        let (result, _) = run(&runtime, input).await;
        assert_eq!(result.outcome, RunOutcome::Error, "{tool}");
        assert_eq!(result.error.unwrap().code, ErrorCode::InvalidDecision);
        assert!(!result
            .messages
            .iter()
            .any(|message| message.control == Some(ControlKind::HeartbeatQuiet)));
    }
}

#[tokio::test]
async fn news_arriving_during_a_quiet_decision_is_processed_before_completion() {
    let inbox = Arc::new(Inbox::new(8, 1024));
    let sender = inbox.clone();
    let (runtime, _) = runtime(unlimited(), move |step| match step {
        1 => {
            sender
                .enqueue("child", "task_completed", "New result")
                .unwrap();
            Turn::Decide(AgentDecision::new(Decision::CompleteSilently {
                summary: "Nothing pending before the new result".into(),
            }))
        }
        _ => done("The new result is ready."),
    });
    let runtime = runtime.with_inbox(inbox);
    let mut input = input();
    input.allow_silent_completion = true;
    let (result, _) = run(&runtime, input).await;
    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(result.steps, 2);
    assert_eq!(
        result.final_answer.as_deref(),
        Some("The new result is ready.")
    );
    assert_eq!(result.messages.last().unwrap().control, None);
    assert!(result
        .messages
        .iter()
        .any(|message| message.control == Some(ControlKind::Inbox)));
}

#[tokio::test]
async fn completes_and_reports_events_in_order() {
    let (runtime, _) = runtime(unlimited(), |_| {
        Turn::Say("hel", AgentDecision::complete("hello"))
    });
    let (result, events) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(result.state, AgentState::Final);
    assert_eq!(result.final_answer.as_deref(), Some("hello"));
    assert_eq!(result.steps, 1);
    assert_eq!(result.messages, vec![Message::assistant("hello")]);
    assert!(result.boundary.is_none() && result.checkpoint.is_none() && result.error.is_none());

    assert_eq!(
        names(&events),
        [
            "state_changed",
            "budget_snapshot",
            "state_changed",
            "reasoning_started",
            "text_delta",
            "decision_created",
            "message_appended",
            "state_changed",
            "completion_accepted",
            "final_created",
        ]
    );
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>());
    assert_eq!(events.last().unwrap().state, AgentState::Final);
}

#[tokio::test]
async fn actions_commit_tool_calls_with_their_results() {
    let (runtime, tools) = runtime(unlimited(), |step| match step {
        1 => act(
            "b1",
            &[
                ("a1", "read", json!({"path": "x"})),
                ("a2", "nope", json!({})),
            ],
        ),
        _ => done("ok"),
    });
    let (result, events) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!((result.steps, result.tool_calls), (2, 1));
    assert_eq!(result.usage.input_tokens, 10);
    assert_eq!(tools.log(), ["start:a1", "end:a1"]);
    assert_eq!(
        statuses(&result),
        [ExecutionStatus::Executed, ExecutionStatus::Rejected]
    );

    // assistant(tool_calls), tool, tool, assistant(final)
    assert_eq!(result.messages.len(), 4);
    let calls: Vec<&str> = result.messages[0]
        .tool_calls
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(calls, ["a1", "a2"]);
    assert_eq!(result.messages[1].tool_call_id.as_deref(), Some("a1"));
    let first = tool_body(&result.messages[1]);
    assert_eq!(first["ok"], true);
    assert_eq!(first["result"]["echo"]["path"], "x");
    assert_eq!(first["evidence"]["id"], "evidence:b1:a1");
    let second = tool_body(&result.messages[2]);
    assert_eq!(second["ok"], false);
    assert_eq!(second["status"], "rejected");
    assert_eq!(second["error"]["code"], "action_unsupported");

    assert_eq!(result.evidence.len(), 2);
    assert!(result.evidence[0].valid && !result.evidence[1].valid);
    assert_eq!(result.iterations.len(), 1);

    // Every committed message is announced exactly once, in order.
    let appended: Vec<Message> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::MessageAppended { message } => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(appended, result.messages);
}

#[tokio::test]
async fn provider_context_survives_tool_execution_and_completion() {
    let (runtime, _) = runtime(unlimited(), |step| {
        let turn = if step == 1 {
            act("b1", &[("a1", "read", json!({}))])
        } else {
            done("finished")
        };
        let Turn::Decide(mut decision) = turn else {
            unreachable!()
        };
        decision.provider_context = Some(mindcode_core::ProviderContext {
            source: "chatgpt:registration".into(),
            model: "test-model".into(),
            items: vec![json!({"type":"reasoning","encrypted_content":format!("state-{step}")})],
        });
        Turn::Decide(decision)
    });
    let (result, events) = run(&runtime, input()).await;
    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(result.messages.len(), 3);
    assert_eq!(
        result.messages[0].provider_context.as_ref().unwrap().items[0]["encrypted_content"],
        "state-1"
    );
    assert!(result.messages[1].provider_context.is_none());
    assert_eq!(
        result.messages[2].provider_context.as_ref().unwrap().items[0]["encrypted_content"],
        "state-2"
    );
    let saved: Vec<Message> =
        serde_json::from_str(&serde_json::to_string(&result.messages).unwrap()).unwrap();
    assert_eq!(saved, result.messages);
    let appended: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::MessageAppended { message } => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(appended, saved);
}

#[tokio::test]
async fn rejected_completion_feeds_back_and_the_run_continues() {
    let (runtime, _) = runtime(unlimited(), |step| match step {
        1 => {
            let Turn::Decide(mut decision) = claim("done already", &[]) else {
                unreachable!()
            };
            decision.assistant_content = "wrapping up".into();
            Turn::Decide(decision)
        }
        2 => claim("still done", &[]),
        3 => act("b1", &[("a1", "read", json!({}))]),
        _ => claim("done", &[("c1", "evidence:b1:a1")]),
    });
    let mut input = input();
    input.criteria = vec![AcceptanceCriterion {
        id: "c1".into(),
        description: "tests pass".into(),
        required: true,
    }];
    let (result, events) = run(&runtime, input).await;

    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!((result.steps, result.completion_rejections), (4, 2));
    // Only what the model wrote stays; an answer that was turned down is never said.
    assert_eq!(result.messages[0], Message::assistant("wrapping up"));
    assert_eq!(result.messages[2].control, result.messages[1].control);
    assert_eq!(result.messages.last(), Some(&Message::assistant("done")));
    assert!(result
        .messages
        .iter()
        .all(|message| !message.content.contains("done already")
            && !message.content.contains("still done")));
    let feedback = &result.messages[1];
    assert_eq!(feedback.control, Some(ControlKind::CompletionRejected));
    assert_eq!(feedback.role, Role::User);
    let body: Value = serde_json::from_str(&feedback.content).unwrap();
    assert_eq!(body["type"], "completion_rejected");
    assert!(body["reasons"][0].as_str().unwrap().contains("tests pass"));
    assert!(names(&events).contains(&"completion_rejected"));
    assert_eq!(result.iterations.len(), 3);
}

#[tokio::test]
async fn ask_user_waits_for_the_matching_answer() {
    let (runtime, _) = runtime(unlimited(), |step| match step {
        1 => ask("which one?"),
        _ => done("the second"),
    });
    let (prompts, mut prompt_ids) = tokio::sync::mpsc::unbounded_channel();
    let (control, remote) = RunControl::new(
        Arc::new(move |event: AgentEvent| {
            if let EventKind::UserInputRequested { prompt_id, .. } = event.kind {
                prompts.send(prompt_id).unwrap();
            }
        }),
        Arc::new(NoHooks),
    );
    let answering = async {
        let prompt_id = prompt_ids.recv().await.unwrap();
        assert!(remote.answer("someone-else", "ignored"));
        assert!(remote.answer(prompt_id, "the second one"));
    };
    let (result, ()) = tokio::join!(runtime.run(input(), control), answering);

    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(
        result.messages,
        vec![
            Message::assistant("which one?"),
            Message::user("the second one"),
            Message::assistant("the second"),
        ]
    );
    assert_eq!(result.iterations, [""]);
}

#[tokio::test]
async fn question_choices_survive_in_history_and_answers_remain_free_text() {
    let choices = vec![
        QuestionOption {
            label: "Current file".into(),
            description: "Keep the change small".into(),
        },
        QuestionOption {
            label: "All files".into(),
            description: String::new(),
        },
    ];
    let scripted_choices = choices.clone();
    let (runtime, _) = runtime(unlimited(), move |step| match step {
        1 => {
            let mut decision = AgentDecision::new(Decision::AskUser {
                question: "Which files?".into(),
                options: scripted_choices.clone(),
            });
            decision.assistant_content = "Which files?".into();
            Turn::Decide(decision)
        }
        _ => done("understood"),
    });
    let (prompts, mut questions) = tokio::sync::mpsc::unbounded_channel();
    let (control, remote) = RunControl::new(
        Arc::new(move |event: AgentEvent| {
            if let EventKind::UserInputRequested {
                prompt_id,
                question,
                options,
            } = event.kind
            {
                prompts.send((prompt_id, question, options)).unwrap();
            }
        }),
        Arc::new(NoHooks),
    );
    let answering = async {
        let (prompt_id, question, options) = questions.recv().await.unwrap();
        assert_eq!(question, "Which files?");
        assert_eq!(options, choices);
        assert!(remote.answer(prompt_id, "Only the two config files"));
    };
    let (result, ()) = tokio::join!(runtime.run(input(), control), answering);
    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(
        result.messages,
        vec![
            Message::assistant(
                "Which files?\n\n1. Current file — Keep the change small\n2. All files"
            ),
            Message::user("Only the two config files"),
            Message::assistant("understood"),
        ]
    );
}

#[tokio::test]
async fn invalid_question_choices_do_not_open_a_pending_question() {
    let (runtime, _) = runtime(unlimited(), |_| {
        Turn::Decide(AgentDecision::new(Decision::AskUser {
            question: "Which files?".into(),
            options: vec![QuestionOption {
                label: " ".into(),
                description: String::new(),
            }],
        }))
    });
    let (result, events) = tokio::time::timeout(Duration::from_secs(1), run(&runtime, input()))
        .await
        .unwrap();
    assert_eq!(result.error.unwrap().code, ErrorCode::InvalidDecision);
    assert!(!names(&events).contains(&"user_input_requested"));
    assert!(result.messages.is_empty());
}

struct Steered(Arc<AtomicBool>);

impl RunHooks for Steered {
    fn yield_requested(&self) -> Option<BoundaryReason> {
        self.0
            .load(Ordering::SeqCst)
            .then_some(BoundaryReason::TaskSteering)
    }
}

#[tokio::test]
async fn a_question_gives_way_to_input_that_arrived_while_it_was_thought_up() {
    let arrived = Arc::new(AtomicBool::new(false));
    let during = arrived.clone();
    let (runtime, _) = runtime(unlimited(), move |_| {
        during.store(true, Ordering::SeqCst);
        ask("which one?")
    });
    let (control, _remote, events) = recording(Arc::new(Steered(arrived)));
    let result = runtime.run(input(), control).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    assert_eq!(
        result.boundary.unwrap().reason,
        BoundaryReason::TaskSteering
    );
    // The question is on record, but nobody is made to wait for an answer.
    assert_eq!(result.messages, vec![Message::assistant("which one?")]);
    assert!(!names(&events.lock().unwrap()).contains(&"user_input_requested"));
}

#[tokio::test(start_paused = true)]
async fn waiting_for_the_user_does_not_consume_the_run_deadline() {
    let config = RunConfig {
        total_timeout: Some(Duration::from_secs(10)),
        ..unlimited()
    };
    let (runtime, _) = runtime(config, |step| match step {
        1 => ask("go on?"),
        _ => done("fine"),
    });
    let (prompts, mut prompt_ids) = tokio::sync::mpsc::unbounded_channel();
    let (control, remote) = RunControl::new(
        Arc::new(move |event: AgentEvent| {
            if let EventKind::UserInputRequested { prompt_id, .. } = event.kind {
                prompts.send(prompt_id).unwrap();
            }
        }),
        Arc::new(NoHooks),
    );
    let answering = async {
        let prompt_id = prompt_ids.recv().await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        remote.answer(prompt_id, "yes");
    };
    let (result, ()) = tokio::join!(runtime.run(input(), control), answering);

    assert_eq!(result.outcome, RunOutcome::Final);
    assert!(result.elapsed < Duration::from_secs(1));
    assert_eq!(result.waited, Duration::from_secs(60));
}

#[tokio::test]
async fn max_steps_yields_with_a_checkpoint() {
    let config = RunConfig {
        max_steps: 2,
        ..unlimited()
    };
    let (runtime, _) = runtime(config, |step| {
        act(
            &format!("b{step}"),
            &[(&format!("a{step}"), "read", json!({"n": step}))],
        )
    });
    let (result, _) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    assert_eq!(result.state, AgentState::Yielded);
    assert_eq!((result.steps, result.tool_calls), (2, 2));
    let boundary = result.boundary.unwrap();
    assert_eq!(boundary.reason, BoundaryReason::MaxSteps);
    assert!(!boundary.suspected_loop);
    let checkpoint = result.checkpoint.unwrap();
    assert_eq!(checkpoint.step_index, 2);
    assert_eq!(checkpoint.completed_action_ids, ["a1", "a2"]);
    assert_eq!(checkpoint.evidence_ids.len(), 2);
    assert!(result.error.is_none());
}

#[tokio::test]
async fn remaining_task_budget_tightens_the_run() {
    let (runtime, _) = runtime(unlimited(), |step| {
        act(&format!("b{step}"), &[("a", "read", json!({"n": step}))])
    });
    let mut input = input();
    input.remaining.steps = Some(1);
    input.allowance = Some(RunAllowance {
        steps: 100,
        tool_calls: None,
        deadline: None,
    });
    let (result, events) = run(&runtime, input).await;

    assert_eq!(result.steps, 1);
    assert_eq!(result.boundary.unwrap().reason, BoundaryReason::MaxSteps);
    assert!(events
        .iter()
        .any(|e| matches!(e.kind, EventKind::BudgetSnapshot { max_steps: 1, .. })));
}

#[tokio::test]
async fn tool_budget_is_checked_before_a_batch_starts() {
    let config = RunConfig {
        max_tool_calls: Some(3),
        ..unlimited()
    };
    let (runtime, tools) = runtime(config, |step| match step {
        1 => act(
            "b1",
            &[
                ("a1", "read", json!({"n": 1})),
                ("a2", "read", json!({"n": 2})),
            ],
        ),
        _ => act(
            "b2",
            &[
                ("a3", "read", json!({"n": 3})),
                ("a4", "read", json!({"n": 4})),
            ],
        ),
    });
    let (result, _) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    assert_eq!(
        result.boundary.unwrap().reason,
        BoundaryReason::MaxToolCalls
    );
    assert_eq!((result.steps, result.tool_calls), (2, 2));
    // The second batch never started and left no trace in the context.
    assert_eq!(tools.log().len(), 4);
    assert_eq!(result.messages.len(), 3);
    assert_eq!(result.observation_batches.len(), 1);
}

struct YieldOnceStarted {
    tools: Arc<Tools>,
    action_id: &'static str,
}

impl RunHooks for YieldOnceStarted {
    fn yield_requested(&self) -> Option<BoundaryReason> {
        let started = format!("start:{}", self.action_id);
        self.tools
            .log()
            .contains(&started)
            .then_some(BoundaryReason::TaskSteering)
    }
}

#[tokio::test]
async fn steering_defers_unstarted_actions_and_refunds_shared_budget() {
    let budget = Arc::new(SharedBudget::new(None, Some(3), None));
    let (runtime, tools) = runtime(unlimited(), |_| {
        act(
            "b1",
            &[
                ("w1", "write", json!({})),
                ("w2", "write", json!({})),
                ("w3", "write", json!({})),
            ],
        )
    });
    let runtime = runtime.with_shared_budget(budget.clone());
    let hooks = Arc::new(YieldOnceStarted {
        tools: tools.clone(),
        action_id: "w1",
    });
    let (control, _remote, _) = recording(hooks);
    let result = runtime.run(input(), control).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    assert_eq!(result.state, AgentState::Yielded);
    assert_eq!(
        statuses(&result),
        [
            ExecutionStatus::Executed,
            ExecutionStatus::Deferred,
            ExecutionStatus::Deferred
        ]
    );
    assert_eq!(
        result.boundary.unwrap().reason,
        BoundaryReason::TaskSteering
    );
    assert_eq!(result.tool_calls, 1);
    assert_eq!(tools.log(), ["start:w1", "end:w1"]);
    // The batch is still committed as a whole, so every tool call is answered.
    assert_eq!(result.messages.len(), 4);
    assert_eq!(tool_body(&result.messages[2])["status"], "deferred");
    assert_eq!(result.iterations, [""]);
    assert_eq!(result.checkpoint.unwrap().completed_action_ids, ["w1"]);
    // Only the started action stays charged.
    assert!(budget.try_reserve_tool_calls(2));
    assert!(!budget.try_reserve_tool_calls(1));
}

#[tokio::test]
async fn steering_stops_actions_queued_in_the_group_under_way() {
    let budget = Arc::new(SharedBudget::new(None, Some(3), None));
    let config = RunConfig {
        max_parallel_actions: 1,
        ..unlimited()
    };
    let (runtime, tools) = runtime(config, |_| {
        act(
            "b1",
            &[
                ("r1", "read", json!({})),
                ("r2", "read", json!({})),
                ("r3", "read", json!({})),
            ],
        )
    });
    let runtime = runtime.with_shared_budget(budget.clone());
    let hooks = Arc::new(YieldOnceStarted {
        tools: tools.clone(),
        action_id: "r1",
    });
    let (control, _remote, _) = recording(hooks);
    let result = runtime.run(input(), control).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    // The three share a group; the ones waiting for a free slot never start.
    assert_eq!(
        statuses(&result),
        [
            ExecutionStatus::Executed,
            ExecutionStatus::Deferred,
            ExecutionStatus::Deferred
        ]
    );
    assert_eq!(
        result.boundary.unwrap().reason,
        BoundaryReason::TaskSteering
    );
    assert_eq!(tools.log(), ["start:r1", "end:r1"]);
    assert_eq!((result.steps, result.tool_calls), (1, 1));
    assert_eq!(
        tool_body(&result.messages[3])["result"]["reason"],
        "task_steering"
    );
    assert!(budget.try_reserve_tool_calls(2));
    assert!(!budget.try_reserve_tool_calls(1));
}

/// Input arrives once the user is asked. `None` never answers.
struct AskedThenSteered {
    asked: Arc<AtomicBool>,
    answer: Option<bool>,
}

#[async_trait]
impl Approver for AskedThenSteered {
    async fn confirm(&self, _: &PermissionRequest) -> bool {
        self.asked.store(true, Ordering::SeqCst);
        match self.answer {
            Some(answer) => answer,
            None => std::future::pending().await,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn input_accepted_during_an_approval_keeps_the_action_from_starting() {
    // Whether the approval is still open or was just granted makes no difference.
    for answer in [None, Some(true)] {
        let asked = Arc::new(AtomicBool::new(false));
        let approver = AskedThenSteered {
            asked: asked.clone(),
            answer,
        };
        let permissions = PermissionController::new(
            PermissionConfig::new(ApprovalMode::AskUser),
            Some(Arc::new(approver)),
        );
        let budget = Arc::new(SharedBudget::new(None, Some(2), None));
        let (runtime, tools) = runtime_with(unlimited(), permissions, |_| {
            act(
                "b1",
                &[("w1", "write", json!({})), ("w2", "write", json!({}))],
            )
        });
        let runtime = runtime.with_shared_budget(budget.clone());
        let (control, _remote, _) = recording(Arc::new(Steered(asked)));
        let began = tokio::time::Instant::now();
        let result = runtime.run(input(), control).await;

        assert_eq!(result.outcome, RunOutcome::Partial);
        // The approval is withdrawn rather than left to time out.
        assert!(began.elapsed() < Duration::from_secs(1));
        assert_eq!(
            statuses(&result),
            [ExecutionStatus::Deferred, ExecutionStatus::Deferred]
        );
        assert_eq!(
            result.boundary.unwrap().reason,
            BoundaryReason::TaskSteering
        );
        assert!(tools.log().is_empty());
        assert_eq!((result.steps, result.tool_calls), (1, 0));
        assert!(budget.try_reserve_tool_calls(2));
    }
}

#[tokio::test]
async fn exhausted_shared_budget_yields() {
    let (runtime, tools) = runtime(unlimited(), |_| {
        act(
            "b1",
            &[("a1", "read", json!({})), ("a2", "read", json!({}))],
        )
    });
    let runtime = runtime.with_shared_budget(Arc::new(SharedBudget::new(Some(5), Some(1), None)));
    let (result, _) = run(&runtime, input()).await;
    assert_eq!(
        result.boundary.unwrap().reason,
        BoundaryReason::SharedBudget
    );
    assert_eq!(result.state, AgentState::Yielded);
    assert!(tools.log().is_empty());

    let (runtime, _) = runtime_shared_steps();
    let (result, _) = run(&runtime, input()).await;
    assert_eq!(
        result.boundary.unwrap().reason,
        BoundaryReason::SharedBudget
    );
    assert_eq!(result.steps, 1);
}

fn runtime_shared_steps() -> (Runtime, Arc<Tools>) {
    let (runtime, tools) = runtime(unlimited(), |step| {
        act(&format!("b{step}"), &[("a", "read", json!({"n": step}))])
    });
    let budget = Arc::new(SharedBudget::new(Some(1), None, None));
    (runtime.with_shared_budget(budget), tools)
}

#[tokio::test(start_paused = true)]
async fn step_timeout_is_a_resumable_boundary() {
    let config = RunConfig {
        step_timeout: Some(Duration::from_secs(5)),
        ..unlimited()
    };
    let (runtime, _) = runtime(config, |step| match step {
        1 => act("b1", &[("a1", "read", json!({}))]),
        _ => Turn::Hang,
    });
    let (result, events) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    assert_eq!(result.state, AgentState::Timeout);
    assert_eq!(result.boundary.unwrap().reason, BoundaryReason::StepTimeout);
    assert_eq!(result.error.unwrap().code, ErrorCode::StepTimeout);
    assert_eq!(result.checkpoint.unwrap().completed_action_ids, ["a1"]);
    assert_eq!(result.steps, 1);
    let tail = names(&events);
    assert_eq!(tail[tail.len() - 2..], ["state_changed", "error_created"]);
}

#[tokio::test(start_paused = true)]
async fn run_timeout_keeps_the_interrupted_batch_in_context() {
    let config = RunConfig {
        total_timeout: Some(Duration::from_secs(10)),
        ..unlimited()
    };
    let (runtime, tools) = runtime(config, |_| {
        act("b1", &[("a1", "write", json!({"sleep_ms": 60_000}))])
    });
    let (result, _) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    assert_eq!(result.state, AgentState::Timeout);
    assert_eq!(statuses(&result), [ExecutionStatus::TimedOut]);
    assert_eq!(result.boundary.unwrap().reason, BoundaryReason::RunTimeout);
    assert_eq!(result.error.unwrap().code, ErrorCode::RunTimeout);
    assert_eq!(tools.log(), ["start:a1"]);
    assert_eq!(result.messages.len(), 2);
    assert_eq!(
        tool_body(&result.messages[1])["error"]["code"],
        "run_timeout"
    );
    assert!(result.checkpoint.unwrap().completed_action_ids.is_empty());
    assert_eq!((result.steps, result.tool_calls), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn action_and_batch_deadlines_time_out_single_actions() {
    let config = RunConfig {
        action_timeout: Some(Duration::from_secs(5)),
        batch_timeout: Some(Duration::from_secs(8)),
        max_parallel_actions: 1,
        ..unlimited()
    };
    let (runtime, _) = runtime(config, |step| match step {
        1 => act(
            "b1",
            &[
                ("slow", "read", json!({"sleep_ms": 6_000})),
                ("fast", "read", json!({"sleep_ms": 1_000})),
                // Its declared deadline replaces both default limits.
                ("declared", "timed", json!({"sleep_ms": 30_000})),
                // Queued behind the others until long after the group deadline.
                ("late", "read", json!({"sleep_ms": 1_000})),
            ],
        ),
        _ => done("ok"),
    });
    let (result, _) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Final);
    let observations = &result.observation_batches[0].observations;
    let codes: Vec<Option<ErrorCode>> = observations
        .iter()
        .map(|o| o.error.as_ref().map(|e| e.code))
        .collect();
    assert_eq!(
        codes,
        [
            Some(ErrorCode::ActionTimeout),
            None,
            None,
            Some(ErrorCode::BatchTimeout)
        ]
    );
    assert_eq!(result.tool_calls, 4);
}

#[tokio::test(start_paused = true)]
async fn host_waits_past_default_deadlines_without_requesting_more_reasoning() {
    let config = RunConfig {
        action_timeout: Some(Duration::from_secs(60)),
        batch_timeout: Some(Duration::from_secs(120)),
        ..unlimited()
    };
    let (runtime, tools) = runtime(config, |step| match step {
        1 => act("b1", &[("a1", "unbounded", json!({"sleep_ms": 600_000}))]),
        _ => done("finished"),
    });
    let started = tokio::time::Instant::now();
    let (result, events) = run(&runtime, input()).await;

    assert!(started.elapsed() >= Duration::from_secs(600));
    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!((result.steps, result.tool_calls), (2, 1));
    assert_eq!(statuses(&result), [ExecutionStatus::Executed]);
    assert_eq!(tools.log(), ["start:a1", "end:a1"]);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::ReasoningStarted { .. }))
            .count(),
        2
    );
}

#[tokio::test(start_paused = true)]
async fn host_waits_still_obey_run_and_shared_task_deadlines() {
    for shared in [false, true] {
        let config = RunConfig {
            total_timeout: (!shared).then_some(Duration::from_secs(5)),
            ..unlimited()
        };
        let (mut runtime, tools) = runtime(config, |_| {
            act("b1", &[("a1", "unbounded", json!({"sleep_ms": 600_000}))])
        });
        if shared {
            runtime = runtime.with_shared_budget(Arc::new(SharedBudget::new(
                None,
                None,
                Some(Duration::from_secs(5)),
            )));
        }
        let (result, _) = run(&runtime, input()).await;

        assert_eq!(result.outcome, RunOutcome::Partial);
        assert_eq!((result.steps, result.tool_calls), (1, 1));
        assert_eq!(statuses(&result), [ExecutionStatus::TimedOut]);
        assert_eq!(tools.log(), ["start:a1"]);
        assert_eq!(
            result.boundary.unwrap().reason,
            if shared {
                BoundaryReason::SharedBudget
            } else {
                BoundaryReason::RunTimeout
            }
        );
    }
}

#[tokio::test]
async fn cancellation_drops_the_run_but_keeps_committed_messages() {
    let (runtime, _) = runtime(unlimited(), |step| match step {
        1 => act("b1", &[("a1", "read", json!({}))]),
        _ => Turn::Hang,
    });
    let (prompts, mut reasoning) = tokio::sync::mpsc::unbounded_channel();
    let (control, remote) = RunControl::new(
        Arc::new(move |event: AgentEvent| {
            if let EventKind::ReasoningStarted { step: 2 } = event.kind {
                prompts.send(()).unwrap();
            }
        }),
        Arc::new(NoHooks),
    );
    let cancelling = async {
        reasoning.recv().await.unwrap();
        remote.cancel();
    };
    let (result, ()) = tokio::join!(runtime.run(input(), control), cancelling);

    assert_eq!(result.outcome, RunOutcome::Cancelled);
    assert_eq!(result.state, AgentState::Cancelled);
    assert_eq!(result.error.unwrap().code, ErrorCode::Cancelled);
    assert_eq!(result.messages.len(), 2);
    assert!(result.checkpoint.is_none());
    assert!(!remote.answer("p", "too late"));
}

#[tokio::test]
async fn cancellation_reports_every_action_of_the_batch_under_way() {
    let (runtime, tools) = runtime(unlimited(), |_| {
        act(
            "b1",
            &[
                ("w1", "write", json!({})),
                ("r2", "read", json!({"sleep_ms": 600_000})),
                ("r3", "read", json!({})),
                ("w4", "write", json!({})),
            ],
        )
    });
    let (control, remote, events) = recording(Arc::new(NoHooks));
    let cancelling = async {
        while !tools.log().contains(&"end:r3".to_string()) {
            tokio::task::yield_now().await;
        }
        remote.cancel();
    };
    let (result, ()) = tokio::join!(runtime.run(input(), control), cancelling);

    assert_eq!(result.outcome, RunOutcome::Cancelled);
    assert_eq!(result.state, AgentState::Cancelled);
    assert_eq!(
        tools.log(),
        ["start:w1", "end:w1", "start:r2", "start:r3", "end:r3"]
    );
    // What ran is on record, and every tool call is answered.
    assert_eq!(
        statuses(&result),
        [
            ExecutionStatus::Executed,
            ExecutionStatus::Interrupted,
            ExecutionStatus::Executed,
            ExecutionStatus::Deferred
        ]
    );
    assert_eq!(result.messages.len(), 5);
    assert_eq!(result.messages[0].tool_calls.len(), 4);
    let answers: Vec<Value> = result.messages[1..].iter().map(tool_body).collect();
    assert_eq!(answers[0]["ok"], true);
    assert_eq!(answers[1]["status"], "interrupted");
    assert_eq!(answers[1]["error"]["code"], "cancelled");
    assert_eq!(answers[2]["ok"], true);
    assert_eq!(answers[3]["status"], "deferred");
    assert_eq!(answers[3]["result"]["reason"], "cancelled");
    assert!(result.evidence[0].valid && !result.evidence[1].valid);

    let appended: Vec<Message> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::MessageAppended { message } => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(appended, result.messages);
}

#[tokio::test(start_paused = true)]
async fn read_only_actions_run_concurrently_and_results_keep_batch_order() {
    let script = |step: u32| match step {
        1 => act(
            "b1",
            &[
                ("r1", "read", json!({"sleep_ms": 30})),
                ("r2", "read", json!({"sleep_ms": 10})),
                ("w1", "write", json!({"sleep_ms": 5})),
                ("r3", "read", json!({})),
            ],
        ),
        _ => done("ok"),
    };
    let (parallel, tools) = runtime(unlimited(), script);
    let (result, _) = run(&parallel, input()).await;
    let order: Vec<&str> = result.observation_batches[0]
        .observations
        .iter()
        .map(|o| o.action.id.as_str())
        .collect();
    assert_eq!(order, ["r1", "r2", "w1", "r3"]);
    assert_eq!(
        tools.log(),
        ["start:r1", "start:r2", "end:r2", "end:r1", "start:w1", "end:w1", "start:r3", "end:r3"]
    );
    assert_eq!(tools.peak.load(Ordering::SeqCst), 2);

    let config = RunConfig {
        max_parallel_actions: 1,
        ..unlimited()
    };
    let (serial, tools) = runtime(config, script);
    run(&serial, input()).await;
    assert_eq!(tools.peak.load(Ordering::SeqCst), 1);
}

struct Deny;

#[async_trait]
impl Approver for Deny {
    async fn confirm(&self, request: &PermissionRequest) -> bool {
        request.action.name != "write"
    }
}

#[tokio::test]
async fn denied_actions_are_reported_to_the_model_without_running() {
    let permissions = PermissionController::new(
        PermissionConfig::new(ApprovalMode::AskUser),
        Some(Arc::new(Deny)),
    );
    let (runtime, tools) = runtime_with(unlimited(), permissions, |step| match step {
        1 => act(
            "b1",
            &[("a1", "write", json!({})), ("a2", "read", json!({}))],
        ),
        _ => done("gave up"),
    });
    let (result, events) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(result.tool_calls, 1);
    assert_eq!(tools.log(), ["start:a2", "end:a2"]);
    let denied = tool_body(&result.messages[1]);
    assert_eq!(denied["status"], "rejected");
    assert_eq!(denied["error"]["reason"], "user_denied");
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ActionValidated { action_id, allowed: false, reason: Some(reason), .. }
            if action_id == "a1" && reason == "user_denied"
    )));
}

#[tokio::test]
async fn repeating_the_same_action_yields_as_no_progress() {
    let (runtime, _) = runtime(unlimited(), |step| {
        act(
            &format!("b{step}"),
            &[(&format!("a{step}"), "read", json!({"path": "same"}))],
        )
    });
    let (result, _) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    assert_eq!(result.steps, 4);
    let boundary = result.boundary.unwrap();
    assert_eq!(boundary.reason, BoundaryReason::NoProgress);
    assert!(boundary.suspected_loop);
}

#[tokio::test]
async fn inbox_messages_are_delivered_before_reasoning_and_before_the_run_completes() {
    let inbox = Arc::new(Inbox::new(8, 1024));
    let first = inbox.enqueue("agent-b", "note", "early").unwrap();
    let late = inbox.clone();
    let (runtime, _) = runtime(unlimited(), move |step| {
        if step == 1 {
            late.enqueue("agent-b", "note", "late").unwrap();
            return Turn::Say("finished", AgentDecision::complete("finished"));
        }
        done("noted")
    });
    let runtime = runtime.with_inbox(inbox.clone());
    let (result, events) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(result.final_answer.as_deref(), Some("noted"));
    // The answer that predates the note is an ordinary reply, not a rejected one.
    assert_eq!((result.steps, result.completion_rejections), (2, 0));
    assert!(!names(&events).contains(&"completion_rejected"));
    assert_eq!(inbox.receipt(&first), ReceiptStatus::Delivered);
    let kinds: Vec<Option<ControlKind>> = result.messages.iter().map(|m| m.control).collect();
    assert_eq!(
        kinds,
        [
            Some(ControlKind::Inbox),
            None,
            Some(ControlKind::Inbox),
            None,
        ]
    );
    assert!(result.messages[0].content.contains("early"));
    assert_eq!(result.messages[1], Message::assistant("finished"));
    assert!(result.messages[2].content.contains("late"));
    assert_eq!(
        names(&events)
            .iter()
            .filter(|n| **n == "inbox_delivered")
            .count(),
        2
    );
}

#[tokio::test]
async fn process_results_arriving_during_reasoning_are_delivered_once_before_the_run_completes() {
    let target = Arc::new(Mutex::new(None::<std::sync::Weak<Runtime>>));
    let sender = target.clone();
    let (runtime, _) = runtime(unlimited(), move |step| {
        if step == 1 {
            sender
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .upgrade()
                .unwrap()
                .notify_process("exec1", "finished output")
                .unwrap();
        }
        done("finished")
    });
    let runtime = Arc::new(runtime);
    *target.lock().unwrap() = Some(Arc::downgrade(&runtime));
    let (result, _) = run(&runtime, input()).await;
    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!((result.steps, result.completion_rejections), (2, 0));
    let delivered: Vec<_> = result
        .messages
        .iter()
        .filter(|message| message.control == Some(ControlKind::Inbox))
        .collect();
    assert_eq!(delivered.len(), 1);
    let notice: Value = serde_json::from_str(&delivered[0].content).unwrap();
    assert_eq!(notice["type"], "process_update");
    assert_eq!(notice["process_id"], "exec1");
    assert_eq!(notice["body"], "finished output");
    assert!(runtime.take_process_updates().is_empty());
}

#[tokio::test]
async fn reasoner_and_decision_errors_end_the_run() {
    let (runtime, _) = runtime(unlimited(), |_| {
        Turn::Fail(AgentError::new(ErrorCode::ProviderError, "boom"))
    });
    let (result, events) = run(&runtime, input()).await;
    assert_eq!(result.outcome, RunOutcome::Error);
    assert_eq!(result.state, AgentState::Error);
    assert_eq!(result.error.unwrap().code, ErrorCode::ProviderError);
    assert_eq!(result.steps, 0);
    assert_eq!(names(&events).last(), Some(&"error_created"));

    let (runtime, _) = runtime_with_empty_batch();
    let (result, _) = run(&runtime, input()).await;
    assert_eq!(result.error.unwrap().code, ErrorCode::InvalidDecision);
    assert!(result.messages.is_empty());
}

fn runtime_with_empty_batch() -> (Runtime, Arc<Tools>) {
    runtime(unlimited(), |_| act("b1", &[]))
}

struct Pressure;

impl RunHooks for Pressure {
    fn context_pressure(&self, messages: &[Message]) -> bool {
        messages.len() > 2
    }
}

#[tokio::test]
async fn context_pressure_yields_before_the_next_reasoning_call() {
    let (runtime, _) = runtime(unlimited(), |step| {
        act(&format!("b{step}"), &[("a", "read", json!({"n": step}))])
    });
    let (control, _remote, _) = recording(Arc::new(Pressure));
    let result = runtime.run(input(), control).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    assert_eq!(
        result.boundary.unwrap().reason,
        BoundaryReason::ContextPressure
    );
    assert_eq!(result.steps, 1);
}

#[tokio::test]
async fn compaction_continuations_keep_unspent_step_and_tool_allowances() {
    for (steps, tools, expected) in [
        (3, 3, BoundaryReason::MaxSteps),
        (10, 2, BoundaryReason::MaxToolCalls),
    ] {
        let config = RunConfig {
            max_steps: steps,
            max_tool_calls: Some(tools),
            ..unlimited()
        };
        let allowance = config.allowance(TaskRemaining::default());
        let (runtime, executed) = runtime(config, |step| {
            act(&format!("b{step}"), &[("a", "read", json!({"n": step}))])
        });
        let (control, _remote, _) = recording(Arc::new(Pressure));
        let first = runtime.run(input(), control).await;
        assert_eq!(
            first.boundary.as_ref().unwrap().reason,
            BoundaryReason::ContextPressure
        );
        assert_eq!((first.steps, first.tool_calls), (1, 1));

        let mut compacted = input();
        compacted.allowance = Some(allowance.remaining_after(&first));
        let (second, _) = run(&runtime, compacted).await;
        assert_eq!(second.boundary.as_ref().unwrap().reason, expected);
        assert_eq!(first.tool_calls + second.tool_calls, tools);
        assert_eq!(executed.log().len(), (tools * 2) as usize);
        if expected == BoundaryReason::MaxSteps {
            assert_eq!(first.steps + second.steps, steps);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn compaction_time_consumes_the_original_run_deadline() {
    let config = RunConfig {
        total_timeout: Some(Duration::from_secs(10)),
        ..unlimited()
    };
    let allowance = config.allowance(TaskRemaining::default());
    let (runtime, _) = runtime(config, |_| {
        act("b", &[("a", "read", json!({"sleep_ms": 1000}))])
    });
    let (control, _remote, _) = recording(Arc::new(Pressure));
    let first = runtime.run(input(), control).await;
    assert_eq!(
        first.boundary.as_ref().unwrap().reason,
        BoundaryReason::ContextPressure
    );
    let mut compacted = input();
    compacted.allowance = Some(allowance.remaining_after(&first));
    tokio::time::sleep(Duration::from_secs(9)).await;
    let (second, _) = run(&runtime, compacted).await;
    assert_eq!(second.steps, 0);
    assert_eq!(second.boundary.unwrap().reason, BoundaryReason::RunTimeout);
}

#[tokio::test(start_paused = true)]
async fn compaction_allowance_preserves_time_excluded_for_user_input() {
    let config = RunConfig {
        total_timeout: Some(Duration::from_secs(10)),
        ..unlimited()
    };
    let allowance = config.allowance(TaskRemaining::default());
    let (runtime, _) = runtime(config, |_| ask("go on?"));
    let (prompts, mut prompt_ids) = tokio::sync::mpsc::unbounded_channel();
    let (control, remote) = RunControl::new(
        Arc::new(move |event: AgentEvent| {
            if let EventKind::UserInputRequested { prompt_id, .. } = event.kind {
                prompts.send(prompt_id).unwrap();
            }
        }),
        Arc::new(Pressure),
    );
    let answering = async {
        let id = prompt_ids.recv().await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        remote.answer(id, "yes");
    };
    let (first, ()) = tokio::join!(runtime.run(input(), control), answering);
    assert_eq!(first.waited, Duration::from_secs(60));
    assert_eq!(
        first.boundary.as_ref().unwrap().reason,
        BoundaryReason::ContextPressure
    );
    let carried = allowance.remaining_after(&first);
    assert_eq!(
        carried.deadline.unwrap(),
        allowance.deadline.unwrap() + first.waited
    );
    tokio::time::sleep(Duration::from_secs(9)).await;
    let (next, _) = self::runtime(unlimited(), |_| done("continued"));
    let mut compacted = input();
    compacted.allowance = Some(carried);
    let (second, _) = run(&next, compacted).await;
    assert_eq!(second.outcome, RunOutcome::Final);
}

#[tokio::test]
async fn exhausted_compaction_allowance_never_calls_the_model() {
    let (runtime, _) = runtime(unlimited(), |_| panic!("no steps remain"));
    let mut compacted = input();
    compacted.allowance = Some(RunAllowance {
        steps: 0,
        tool_calls: Some(0),
        deadline: None,
    });
    let (result, _) = run(&runtime, compacted).await;
    assert_eq!(result.steps, 0);
    assert_eq!(result.boundary.unwrap().reason, BoundaryReason::MaxSteps);
}

#[tokio::test]
async fn context_updates_are_checked_each_step_and_committed_once() {
    let version = Arc::new(AtomicUsize::new(0));
    let changes = version.clone();
    let (runtime, _) = runtime(unlimited(), move |step| match step {
        1 => {
            changes.store(1, Ordering::SeqCst);
            act("b1", &[("a1", "read", json!({}))])
        }
        2 => act("b2", &[("a2", "read", json!({}))]),
        _ => done("finished"),
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let refreshes = calls.clone();
    let runtime = runtime.with_context_updates(Arc::new(move |messages| {
        refreshes.fetch_add(1, Ordering::SeqCst);
        let latest = format!("skills-v{}", version.load(Ordering::SeqCst));
        let previous = messages
            .iter()
            .rev()
            .find(|message| message.control == Some(ControlKind::Skills));
        if previous.is_some_and(|message| message.content == latest) {
            Vec::new()
        } else {
            vec![Message::control(ControlKind::Skills, latest)]
        }
    }));
    let (result, events) = run(&runtime, input()).await;

    assert_eq!(result.outcome, RunOutcome::Final);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let mut disclosed = Vec::new();
    for event in &events {
        match &event.kind {
            EventKind::MessageAppended { message }
                if message.control == Some(ControlKind::Skills) =>
            {
                disclosed.push(message.content.as_str());
            }
            EventKind::ReasoningStarted { step: 1 } => assert_eq!(disclosed, ["skills-v0"]),
            EventKind::ReasoningStarted { step: 2 | 3 } => {
                assert_eq!(disclosed, ["skills-v0", "skills-v1"]);
            }
            _ => {}
        }
    }
    let appended: Vec<Message> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::MessageAppended { message } => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(appended, result.messages);
    assert_eq!(disclosed, ["skills-v0", "skills-v1"]);

    let mut next = input();
    next.messages.extend(result.messages);
    let (result, _) = run(&runtime, next).await;
    assert!(result
        .messages
        .iter()
        .all(|message| message.control != Some(ControlKind::Skills)));
}

#[tokio::test]
async fn context_updates_count_towards_capacity_before_reasoning() {
    let (runtime, _) = runtime(unlimited(), |_| panic!("context is already full"));
    let update = Message::control(ControlKind::Skills, "new skill");
    let supplied = update.clone();
    let runtime = runtime.with_context_updates(Arc::new(move |_| vec![supplied.clone()]));
    let (control, _remote, events) = recording(Arc::new(Pressure));
    let result = runtime.run(input(), control).await;

    assert_eq!(result.outcome, RunOutcome::Partial);
    assert_eq!(
        result.boundary.unwrap().reason,
        BoundaryReason::ContextPressure
    );
    assert_eq!(result.steps, 0);
    assert_eq!(result.messages, std::slice::from_ref(&update));
    assert!(events.lock().unwrap().iter().any(|event| {
        matches!(&event.kind, EventKind::MessageAppended { message } if message == &update)
    }));
}

#[tokio::test]
async fn context_refresh_obeys_run_and_shared_deadlines() {
    for shared in [false, true] {
        let config = RunConfig {
            total_timeout: (!shared).then_some(Duration::from_millis(20)),
            ..unlimited()
        };
        let (mut runtime, _) = runtime(config, |_| panic!("refresh exhausted the deadline"));
        if shared {
            runtime = runtime.with_shared_budget(Arc::new(SharedBudget::new(
                Some(1),
                None,
                Some(Duration::from_millis(20)),
            )));
        }
        let update = Message::control(ControlKind::Skills, "new skill");
        let supplied = update.clone();
        let runtime = runtime.with_context_updates(Arc::new(move |_| {
            std::thread::sleep(Duration::from_millis(30));
            vec![supplied.clone()]
        }));
        let (result, events) = run(&runtime, input()).await;

        assert_eq!(result.outcome, RunOutcome::Partial);
        assert_eq!(result.steps, 0);
        assert_eq!(result.messages, [update]);
        assert_eq!(
            result.boundary.unwrap().reason,
            if shared {
                BoundaryReason::SharedBudget
            } else {
                BoundaryReason::RunTimeout
            }
        );
        assert!(!events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ReasoningStarted { .. })));
    }
}

#[tokio::test]
async fn run_future_can_be_spawned() {
    let (runtime, _) = runtime(unlimited(), |_| done("ok"));
    let runtime = Arc::new(runtime);
    let (control, _remote) = RunControl::detached();
    let result = tokio::spawn(async move { runtime.run(input(), control).await })
        .await
        .unwrap();
    assert_eq!(result.outcome, RunOutcome::Final);
}

#[test]
fn invalid_config_is_refused() {
    let zero_steps = RunConfig {
        max_steps: 0,
        ..RunConfig::default()
    };
    assert!(zero_steps.validate().is_err());
    let zero_timeout = RunConfig {
        step_timeout: Some(Duration::ZERO),
        ..RunConfig::default()
    };
    assert!(zero_timeout.validate().is_err());
    assert!(RunConfig::default().validate().is_ok());
}
