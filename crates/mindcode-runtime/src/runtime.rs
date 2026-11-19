use crate::config::{RunConfig, RunInput};
use crate::control::{ContextUpdates, EventSink, RunControl};
use crate::gate::DefaultCompletionGate;
use crate::inbox::{Inbox, InboxError};
use crate::permissions::PermissionController;
use crate::react_loop::{LoopState, ReactLoop};
use crate::shared_budget::SharedBudget;
use mindcode_core::{
    new_id, now_ms, ActionExecutor, AgentError, AgentEvent, AgentState, BoundaryReason,
    CompletionGate, ContinuationCheckpoint, ErrorCode, EventKind, ExecutionBoundary,
    ExecutionStatus, Message, Reasoner, RunOutcome, RunResult, StateMachine,
};
use std::sync::{Arc, Mutex};
use tokio::time::Instant;

/// Why the loop stopped.
pub(crate) enum Exit {
    Final {
        final_answer: String,
        summary: String,
    },
    /// Stopped at a safe boundary; the task continues in another Run.
    Yield(ExecutionBoundary),
    /// A step or the whole Run exceeded its deadline.
    Timeout(BoundaryReason),
    Error(AgentError),
    Cancelled,
}

/// Owns the Run's state machine and numbers its events.
pub(crate) struct Emitter {
    run_id: String,
    sink: EventSink,
    inner: Mutex<(StateMachine, u64)>,
}

impl Emitter {
    fn new(run_id: String, sink: EventSink) -> Self {
        Self {
            run_id,
            sink,
            inner: Mutex::new((StateMachine::new(), 0)),
        }
    }

    fn send(&self, inner: &mut (StateMachine, u64), kind: EventKind) {
        inner.1 += 1;
        (self.sink)(AgentEvent {
            seq: inner.1,
            run_id: self.run_id.clone(),
            timestamp_ms: now_ms(),
            state: inner.0.state(),
            kind,
        });
    }

    // The sink runs under the lock so that delivery order matches `seq`.
    pub fn emit(&self, kind: EventKind) {
        let mut inner = self.inner.lock().unwrap();
        self.send(&mut inner, kind);
    }

    pub fn transition(&self, to: AgentState) -> Result<(), Exit> {
        let mut inner = self.inner.lock().unwrap();
        let from = inner
            .0
            .transition(to)
            .map_err(|message| Exit::Error(AgentError::new(ErrorCode::Internal, message)))?;
        self.send(&mut inner, EventKind::StateChanged { from, to });
        Ok(())
    }
}

/// Executes Runs with a fixed set of collaborators. One Run at a time per
/// conversation; the caller owns the conversation and the task.
pub struct Runtime {
    pub(crate) config: RunConfig,
    pub(crate) reasoner: Arc<dyn Reasoner>,
    pub(crate) executor: Arc<dyn ActionExecutor>,
    pub(crate) gate: Arc<dyn CompletionGate>,
    pub(crate) permissions: Arc<PermissionController>,
    pub(crate) inbox: Option<Arc<Inbox>>,
    pub(crate) process_inbox: Inbox,
    pub(crate) shared_budget: Option<Arc<SharedBudget>>,
    pub(crate) context_updates: Option<ContextUpdates>,
}

impl Runtime {
    pub fn new(
        config: RunConfig,
        reasoner: Arc<dyn Reasoner>,
        executor: Arc<dyn ActionExecutor>,
        permissions: Arc<PermissionController>,
    ) -> Result<Self, String> {
        config.validate()?;
        Ok(Self {
            config,
            reasoner,
            executor,
            gate: Arc::new(DefaultCompletionGate),
            permissions,
            inbox: None,
            process_inbox: Inbox::new(64, 512 * 1024),
            shared_budget: None,
            context_updates: None,
        })
    }

    pub fn with_gate(mut self, gate: Arc<dyn CompletionGate>) -> Self {
        self.gate = gate;
        self
    }

    pub fn with_inbox(mut self, inbox: Arc<Inbox>) -> Self {
        self.inbox = Some(inbox);
        self
    }

    pub fn with_shared_budget(mut self, budget: Arc<SharedBudget>) -> Self {
        self.shared_budget = Some(budget);
        self
    }

    pub fn with_context_updates(mut self, updates: ContextUpdates) -> Self {
        self.context_updates = Some(updates);
        self
    }

    pub fn notify_process(&self, process_id: &str, body: &str) -> Result<(), InboxError> {
        self.process_inbox
            .enqueue(process_id, "process_update", body)
            .map(|_| ())
    }

    pub fn take_process_updates(&self) -> Vec<mindcode_core::Message> {
        self.process_inbox
            .drain()
            .into_iter()
            .map(|message| message.to_context_message())
            .collect()
    }

    pub fn estimate_tokens(
        &self,
        messages: &[mindcode_core::Message],
        criteria: &[mindcode_core::AcceptanceCriterion],
    ) -> u64 {
        self.reasoner.estimate_tokens(messages, criteria)
    }

    pub fn context_updates(
        &self,
        messages: &[mindcode_core::Message],
    ) -> Vec<mindcode_core::Message> {
        self.context_updates
            .as_ref()
            .map_or_else(Vec::new, |updates| updates(messages))
    }

    pub fn take_agent_messages(&self) -> Vec<mindcode_core::Message> {
        self.inbox.as_ref().map_or_else(Vec::new, |inbox| {
            inbox
                .drain()
                .into_iter()
                .map(|message| message.to_context_message())
                .collect()
        })
    }

    pub fn allowance(&self, remaining: crate::TaskRemaining) -> crate::RunAllowance {
        self.config.allowance(remaining)
    }

    pub fn shared_deadline(&self) -> Option<Instant> {
        self.shared_budget
            .as_ref()
            .and_then(|budget| budget.deadline())
    }

    pub fn config(&self) -> &RunConfig {
        &self.config
    }

    pub fn permissions(&self) -> &PermissionController {
        &self.permissions
    }

    /// Runs until the task completes, a boundary is reached, an error occurs
    /// or the Run is cancelled. Cancellation drops whatever is in flight;
    /// messages already committed stay in the result, and so does what is
    /// known about the tool calls that were under way.
    pub async fn run(&self, mut input: RunInput, mut control: RunControl) -> RunResult {
        let started = Instant::now();
        let emitter = Emitter::new(input.run_id.clone(), control.events.clone());
        let mut state = LoopState::new(std::mem::take(&mut input.messages));
        let exit = {
            let work = ReactLoop::new(
                self,
                &input,
                &emitter,
                control.hooks.as_ref(),
                &mut control.answers,
                &mut state,
            )
            .run();
            tokio::pin!(work);
            tokio::select! {
                biased;
                _ = control.cancel.cancelled() => Exit::Cancelled,
                exit = &mut work => exit,
            }
        };
        let exit = state
            .close_batch(&emitter, &input.run_id)
            .err()
            .unwrap_or(exit);
        finish(input.run_id, &emitter, state, exit, started)
    }
}

fn finish(
    run_id: String,
    emitter: &Emitter,
    mut state: LoopState,
    exit: Exit,
    started: Instant,
) -> RunResult {
    let pending_text = std::mem::take(&mut *state.pending_text.lock().unwrap());
    if !pending_text.is_empty() {
        emitter.emit(EventKind::TextDelta {
            delta: pending_text.clone(),
        });
        let message = Message::assistant(pending_text);
        emitter.emit(EventKind::MessageAppended {
            message: message.clone(),
        });
        state.messages.push(message);
    }
    let mut final_answer = None;
    let mut summary = None;
    let mut error = None;
    let mut boundary = None;
    let (agent_state, outcome) = match exit {
        Exit::Final {
            final_answer: answer,
            summary: text,
        } => {
            final_answer = Some(answer);
            summary = Some(text);
            (AgentState::Final, RunOutcome::Final)
        }
        Exit::Yield(reached) => {
            boundary = Some(reached);
            (AgentState::Yielded, RunOutcome::Partial)
        }
        Exit::Timeout(reason) => {
            let code = match reason {
                BoundaryReason::StepTimeout => ErrorCode::StepTimeout,
                _ => ErrorCode::RunTimeout,
            };
            error = Some(AgentError::recoverable(
                code,
                format!("run stopped at {}", reason.as_str()),
            ));
            boundary = Some(ExecutionBoundary {
                reason,
                suspected_loop: false,
            });
            (AgentState::Timeout, RunOutcome::Partial)
        }
        Exit::Error(cause) => {
            error = Some(cause);
            (AgentState::Error, RunOutcome::Error)
        }
        Exit::Cancelled => {
            error = Some(AgentError::new(ErrorCode::Cancelled, "run cancelled"));
            (AgentState::Cancelled, RunOutcome::Cancelled)
        }
    };

    // Only an already reported internal error can make this transition illegal.
    let _ = emitter.transition(agent_state);
    if let (Some(answer), Some(summary)) = (&final_answer, summary) {
        emitter.emit(EventKind::CompletionAccepted { summary });
        emitter.emit(EventKind::FinalCreated {
            final_answer: answer.clone(),
        });
    }
    if let Some(error) = &error {
        emitter.emit(EventKind::ErrorCreated {
            error: error.clone(),
        });
    }

    let checkpoint = boundary.as_ref().map(|boundary| ContinuationCheckpoint {
        id: new_id("ckpt"),
        source_run_id: run_id.clone(),
        step_index: state.steps,
        completed_action_ids: state
            .batches
            .iter()
            .flat_map(|batch| &batch.observations)
            .filter(|o| o.status == ExecutionStatus::Executed)
            .map(|o| o.action.id.clone())
            .collect(),
        evidence_ids: state.evidence.iter().map(|e| e.id.clone()).collect(),
        boundary: boundary.clone(),
    });
    let mut messages = state.messages;
    RunResult {
        run_id,
        state: agent_state,
        outcome,
        final_answer,
        error,
        steps: state.steps,
        tool_calls: state.tool_calls,
        completion_rejections: state.completion_rejections,
        usage: state.usage,
        messages: messages.split_off(state.base_len),
        observation_batches: state.batches,
        evidence: state.evidence,
        iterations: state.iterations,
        boundary,
        checkpoint,
        // Time spent waiting for the user is not the Run's.
        elapsed: started.elapsed().saturating_sub(state.waited),
        waited: state.waited,
    }
}
