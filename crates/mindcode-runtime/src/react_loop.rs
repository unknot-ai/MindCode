use crate::config::RunInput;
use crate::control::{RunHooks, UserAnswer};
use crate::runtime::{Emitter, Exit, Runtime};
use crate::scheduler::execution_groups;
use futures::stream::{self, StreamExt};
use mindcode_core::run_report::{batch_fingerprint, rejection_fingerprint};
use mindcode_core::{
    format_question, new_id, repeated_iteration_pattern, validate_question, ActionBatch,
    ActionContext, ActionTimeout, AgentDecision, AgentError, AgentState, BoundaryReason,
    CompletionClaim, ControlKind, Decision, ErrorCode, EventKind, Evidence, ExecutionBoundary,
    ExecutionPermit, GateContext, Message, Observation, ObservationBatch, PreparedAction,
    ProviderContext, QuestionOption, ReasonRequest, Risk, ToolCall, Usage,
};
use serde_json::json;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{timeout_at, Instant};

/// `Err` carries the reason the loop stops.
type Step<T = ()> = Result<T, Exit>;

/// How often a Run waiting for an approval looks for a request to yield.
const YIELD_POLL: Duration = Duration::from_millis(50);

/// A batch whose tool calls have not entered the context yet.
pub(crate) struct OpenBatch {
    batch: ActionBatch,
    /// What the model wrote next to the tool calls.
    content: String,
    provider_context: Option<ProviderContext>,
    /// What became of each action, in batch order.
    observations: Mutex<Vec<Option<Observation>>>,
}

/// Everything a Run accumulates. Lives outside the loop future so that it
/// survives the future being dropped on cancellation.
pub(crate) struct LoopState {
    pub messages: Vec<Message>,
    /// Number of messages the Run started with.
    pub base_len: usize,
    pub steps: u32,
    pub tool_calls: u32,
    pub completion_rejections: u32,
    pub usage: Usage,
    pub batches: Vec<ObservationBatch>,
    pub evidence: Vec<Evidence>,
    pub iterations: Vec<String>,
    /// Time spent waiting for the user.
    pub waited: Duration,
    /// Buffered heartbeat text survives a cancelled reasoning future.
    pub pending_text: Mutex<String>,
    /// The batch under way.
    open: Option<OpenBatch>,
}

impl LoopState {
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            base_len: messages.len(),
            messages,
            steps: 0,
            tool_calls: 0,
            completion_rejections: 0,
            usage: Usage::default(),
            batches: Vec::new(),
            evidence: Vec::new(),
            iterations: Vec::new(),
            waited: Duration::ZERO,
            pending_text: Mutex::new(String::new()),
            open: None,
        }
    }

    fn commit(&mut self, emitter: &Emitter, message: Message) {
        emitter.emit(EventKind::MessageAppended {
            message: message.clone(),
        });
        self.messages.push(message);
    }

    /// Moves the batch under way into the context: the tool calls together
    /// with one result each. Only a cancelled Run leaves actions that never
    /// started.
    pub fn close_batch(&mut self, emitter: &Emitter, run_id: &str) -> Step {
        let Some(open) = self.open.take() else {
            return Ok(());
        };
        emitter.transition(AgentState::Observing)?;
        let batch = open.batch;
        let observations: Vec<Observation> = open
            .observations
            .into_inner()
            .unwrap()
            .into_iter()
            .zip(&batch.actions)
            .map(|(known, action)| {
                known.unwrap_or_else(|| Observation::deferred(action.clone(), "cancelled"))
            })
            .collect();
        let calls = batch
            .actions
            .iter()
            .map(|action| ToolCall {
                id: action.id.clone(),
                name: action.name.clone(),
                arguments: action.arguments.clone(),
            })
            .collect();
        let mut messages = vec![Message::assistant_tool_calls(open.content, calls)
            .with_provider_context(open.provider_context)];
        for observation in &observations {
            let evidence = Evidence::from_observation(run_id, &batch.id, observation);
            messages.push(observation.tool_message(&evidence));
            emitter.emit(EventKind::ObservationCreated {
                batch_id: batch.id.clone(),
                observation: observation.clone(),
                evidence: evidence.clone(),
            });
            self.evidence.push(evidence);
        }

        // The tool calls and all of their results enter the context together.
        emitter.transition(AgentState::ContextUpdating)?;
        for message in messages {
            self.commit(emitter, message);
        }
        let observed = ObservationBatch {
            batch_id: batch.id,
            observations,
        };
        self.iterations.push(batch_fingerprint(&observed));
        self.batches.push(observed);
        Ok(())
    }
}

/// The earliest of the deadlines that are set; the first one wins a tie.
fn earliest<T>(deadlines: impl IntoIterator<Item = (Option<Instant>, T)>) -> Option<(Instant, T)> {
    deadlines
        .into_iter()
        .filter_map(|(at, tag)| at.map(|at| (at, tag)))
        .min_by_key(|(at, _)| *at)
}

/// `text` as it enters the context, preceded by whatever else the model wrote
/// in the same turn.
fn after(said: &str, text: &str) -> String {
    if said.trim().is_empty() || said == text {
        text.to_string()
    } else {
        format!("{said}\n\n{text}")
    }
}

fn boundary(reason: BoundaryReason) -> Exit {
    Exit::Yield(ExecutionBoundary {
        reason,
        suspected_loop: false,
    })
}

fn stop(reason: BoundaryReason) -> Exit {
    match reason {
        BoundaryReason::StepTimeout | BoundaryReason::RunTimeout => Exit::Timeout(reason),
        _ => boundary(reason),
    }
}

pub(crate) struct ReactLoop<'a> {
    rt: &'a Runtime,
    input: &'a RunInput,
    emitter: &'a Emitter,
    hooks: &'a dyn RunHooks,
    answers: &'a mut mpsc::UnboundedReceiver<UserAnswer>,
    state: &'a mut LoopState,
    max_steps: u32,
    max_tool_calls: Option<u32>,
    deadline: Option<Instant>,
    allow_silent_completion: bool,
}

impl<'a> ReactLoop<'a> {
    pub fn new(
        rt: &'a Runtime,
        input: &'a RunInput,
        emitter: &'a Emitter,
        hooks: &'a dyn RunHooks,
        answers: &'a mut mpsc::UnboundedReceiver<UserAnswer>,
        state: &'a mut LoopState,
    ) -> Self {
        let fresh = rt.config.allowance(input.remaining);
        let allowance = input.allowance.map_or(fresh, |carry| fresh.tighten(carry));
        Self {
            rt,
            input,
            emitter,
            hooks,
            answers,
            state,
            max_steps: allowance.steps,
            max_tool_calls: allowance.tool_calls,
            deadline: allowance.deadline,
            allow_silent_completion: input.allow_silent_completion && input.criteria.is_empty(),
        }
    }

    pub async fn run(mut self) -> Exit {
        match self.drive().await {
            Err(exit) => exit,
            Ok(never) => match never {},
        }
    }

    async fn drive(&mut self) -> Step<Infallible> {
        self.emitter.transition(AgentState::ContextBuilding)?;
        self.emitter.emit(EventKind::BudgetSnapshot {
            max_steps: self.max_steps,
            max_tool_calls: self.max_tool_calls,
            total_timeout_ms: self
                .deadline
                .map(|at| at.saturating_duration_since(Instant::now()).as_millis() as u64),
        });
        self.emitter.transition(AgentState::Thinking)?;
        loop {
            self.admit()?;
            let decision = self.reason().await?;
            let said = decision.assistant_content;
            let context = decision.provider_context;
            match decision.decision {
                Decision::Actions { batch } => self.act(batch, said, context).await?,
                Decision::AskUser { question, options } => {
                    self.ask_user(said, question, options, context).await?
                }
                Decision::Complete {
                    final_answer,
                    claim,
                } => {
                    self.complete(said, final_answer, claim, context, false)
                        .await?
                }
                Decision::CompleteSilently { summary } => {
                    let claim = CompletionClaim {
                        summary: summary.clone(),
                        ..CompletionClaim::default()
                    };
                    self.complete(said, summary, claim, context, true).await?
                }
            }
        }
    }

    fn commit(&mut self, message: Message) {
        self.state.commit(self.emitter, message);
    }

    /// Keeps what the model wrote next to a completion that does not end the Run.
    fn keep(&mut self, said: String, context: Option<ProviderContext>) {
        if !said.trim().is_empty() || context.is_some() {
            self.commit(Message::assistant(said).with_provider_context(context));
        }
    }

    /// Records what became of one action of the batch under way.
    fn file(&self, index: usize, observation: Observation) {
        if let Some(open) = &self.state.open {
            open.observations.lock().unwrap()[index] = Some(observation);
        }
    }

    fn shared_deadline(&self) -> Option<Instant> {
        self.rt.shared_budget.as_ref().and_then(|b| b.deadline())
    }

    /// The deadline that has already passed, if any.
    fn expired(&self) -> Option<BoundaryReason> {
        let now = Instant::now();
        earliest([
            (self.deadline, BoundaryReason::RunTimeout),
            (self.shared_deadline(), BoundaryReason::SharedBudget),
        ])
        .filter(|(at, _)| *at <= now)
        .map(|(_, reason)| reason)
    }

    /// Why no further action may start, if anything asks the Run to stop.
    fn halted(&self) -> Option<BoundaryReason> {
        self.expired().or_else(|| self.hooks.yield_requested())
    }

    /// Waiting for a person does not count against the Run.
    fn extend(&mut self, waited: Duration) {
        self.deadline = self.deadline.map(|at| at + waited);
        self.state.waited += waited;
    }

    /// Runs a reasoning or gate call under the step and Run deadlines.
    async fn bounded<T>(&self, call: impl Future<Output = T>) -> Step<T> {
        let step = self.rt.config.step_timeout.map(|d| Instant::now() + d);
        let limit = earliest([
            (step, BoundaryReason::StepTimeout),
            (self.deadline, BoundaryReason::RunTimeout),
            (self.shared_deadline(), BoundaryReason::SharedBudget),
        ]);
        match limit {
            None => Ok(call.await),
            Some((at, reason)) => timeout_at(at, call).await.map_err(|_| stop(reason)),
        }
    }

    /// Safety checks before each reasoning call.
    fn admit(&mut self) -> Step {
        if self.state.steps >= self.max_steps {
            return Err(Exit::Yield(ExecutionBoundary {
                reason: BoundaryReason::MaxSteps,
                suspected_loop: repeated_iteration_pattern(&self.state.iterations).is_some(),
            }));
        }
        self.deliver_inbox();
        if repeated_iteration_pattern(&self.state.iterations).is_some() {
            return Err(Exit::Yield(ExecutionBoundary {
                reason: BoundaryReason::NoProgress,
                suspected_loop: true,
            }));
        }
        if let Some(reason) = self.hooks.yield_requested() {
            return Err(boundary(reason));
        }
        if let Some(reason) = self.expired() {
            return Err(stop(reason));
        }
        if let Some(updates) = &self.rt.context_updates {
            for message in updates(&self.state.messages) {
                self.commit(message);
            }
        }
        if let Some(reason) = self.expired() {
            return Err(stop(reason));
        }
        if self.hooks.context_pressure(&self.state.messages) {
            return Err(boundary(BoundaryReason::ContextPressure));
        }
        if let Some(budget) = &self.rt.shared_budget {
            if !budget.try_take_step() {
                return Err(boundary(BoundaryReason::SharedBudget));
            }
        }
        Ok(())
    }

    fn deliver_inbox(&mut self) {
        let mut delivered = self
            .rt
            .inbox
            .as_ref()
            .map_or_else(Vec::new, |inbox| inbox.drain());
        delivered.extend(self.rt.process_inbox.drain());
        if delivered.is_empty() {
            return;
        }
        self.allow_silent_completion = false;
        self.emitter.emit(EventKind::InboxDelivered {
            message_ids: delivered.iter().map(|m| m.id.clone()).collect(),
        });
        for message in &delivered {
            self.commit(message.to_context_message());
        }
    }

    async fn reason(&mut self) -> Step<AgentDecision> {
        let step = self.state.steps + 1;
        self.emitter.emit(EventKind::ReasoningStarted { step });
        let emitter = self.emitter;
        let quiet_allowed = self.allow_silent_completion;
        let buffer = &self.state.pending_text;
        let on_text = move |delta: &str| {
            if quiet_allowed {
                buffer.lock().unwrap().push_str(delta);
            } else {
                emitter.emit(EventKind::TextDelta {
                    delta: delta.to_string(),
                });
            }
        };
        let request = ReasonRequest {
            run_id: &self.input.run_id,
            step,
            messages: &self.state.messages,
            criteria: &self.input.criteria,
            allow_silent_completion: quiet_allowed,
            on_text: &on_text,
        };
        let result = self.bounded(self.rt.reasoner.decide(request)).await;
        let silent = quiet_allowed
            && matches!(
                &result,
                Ok(Ok(AgentDecision {
                    decision: Decision::CompleteSilently { summary },
                    ..
                })) if !summary.trim().is_empty()
            );
        let text = std::mem::take(&mut *buffer.lock().unwrap());
        // The completion decision is not known until streaming has ended.
        if !silent && !text.is_empty() {
            emitter.emit(EventKind::TextDelta {
                delta: text.clone(),
            });
        }
        let mut decision = result?.map_err(Exit::Error)?;
        if let Decision::CompleteSilently { summary } = &decision.decision {
            if !quiet_allowed || summary.trim().is_empty() {
                return Err(Exit::Error(AgentError::new(
                    ErrorCode::InvalidDecision,
                    "silent completion requires an eligible default heartbeat and a nonempty summary",
                )));
            }
            if decision.assistant_content.is_empty() {
                decision.assistant_content = text;
            }
        } else if !decision.assistant_content.is_empty() || !text.is_empty() {
            self.allow_silent_completion = false;
        }
        self.state.steps = step;
        self.state.usage.add(decision.usage);

        let (batch_id, actions) = match &decision.decision {
            Decision::Actions { batch } => {
                batch.validate().map_err(|message| {
                    Exit::Error(AgentError::new(ErrorCode::InvalidDecision, message))
                })?;
                (Some(batch.id.clone()), batch.actions.clone())
            }
            _ => (None, Vec::new()),
        };
        self.emitter.emit(EventKind::DecisionCreated {
            step,
            decision: decision.decision.kind_name().to_string(),
            batch_id,
            actions,
            usage: decision.usage,
        });
        Ok(decision)
    }

    async fn act(
        &mut self,
        batch: ActionBatch,
        content: String,
        provider_context: Option<ProviderContext>,
    ) -> Step {
        self.emitter.transition(AgentState::ActionValidating)?;
        let ctx = ActionContext {
            session_id: self.input.session_id.clone(),
            task_id: self.input.task_id.clone(),
            run_id: self.input.run_id.clone(),
            agent_id: self.input.agent_id.clone(),
            step: self.state.steps,
        };
        let mut observations: Vec<Option<Observation>> = vec![None; batch.actions.len()];
        // Position in the batch next to each action that passed preparation.
        let mut prepared: Vec<(usize, PreparedAction)> = Vec::new();
        for (index, action) in batch.actions.iter().enumerate() {
            match self.rt.executor.prepare(&ctx, action) {
                Ok(action) => {
                    if action.risk != Risk::ReadOnly || action.requires_confirmation {
                        self.allow_silent_completion = false;
                    }
                    prepared.push((index, action));
                }
                Err(error) => {
                    self.allow_silent_completion = false;
                    self.emitter.emit(EventKind::ActionValidated {
                        action_id: action.id.clone(),
                        allowed: false,
                        risk: None,
                        reason: error.reason.clone().or(Some(error.message.clone())),
                    });
                    observations[index] = Some(Observation::rejected(action.clone(), error));
                }
            }
        }

        // Budget is checked for the whole batch before anything starts.
        let wanted = prepared.len() as u32;
        if self
            .max_tool_calls
            .is_some_and(|max| self.state.tool_calls + wanted > max)
        {
            return Err(boundary(BoundaryReason::MaxToolCalls));
        }
        if let Some(budget) = &self.rt.shared_budget {
            if !budget.try_reserve_tool_calls(wanted) {
                return Err(boundary(BoundaryReason::SharedBudget));
            }
        }

        let groups = execution_groups(&prepared.iter().map(|(_, p)| p).collect::<Vec<_>>());
        // From here on the batch is kept where it outlives this future.
        self.state.open = Some(OpenBatch {
            batch,
            content,
            provider_context,
            observations: Mutex::new(observations),
        });
        let mut stopping: Option<BoundaryReason> = None;
        for group in groups {
            let mut permits: Vec<(usize, ExecutionPermit)> = Vec::new();
            for &slot in &group {
                let (index, action) = &prepared[slot];
                let verdict = match stopping {
                    Some(reason) => Err(reason),
                    None => self.authorize(&ctx, action).await,
                };
                let verdict = match verdict {
                    Ok(verdict) => verdict,
                    Err(reason) => {
                        stopping = Some(reason);
                        self.file(
                            *index,
                            Observation::deferred(action.action.clone(), reason.as_str()),
                        );
                        self.refund(1);
                        continue;
                    }
                };
                self.emitter.emit(EventKind::ActionValidated {
                    action_id: action.action.id.clone(),
                    allowed: verdict.is_ok(),
                    risk: Some(action.risk),
                    reason: verdict.as_ref().err().and_then(|e| e.reason.clone()),
                });
                match verdict {
                    Ok(permit) => permits.push((slot, permit)),
                    Err(error) => {
                        self.file(*index, Observation::rejected(action.action.clone(), error));
                        self.refund(1);
                    }
                }
            }
            if permits.is_empty() {
                continue;
            }

            self.emitter.transition(AgentState::ActionExecuting)?;
            self.state.tool_calls += permits.len() as u32;
            let group_deadline = self.rt.config.batch_timeout.map(|d| Instant::now() + d);
            let runs = permits.into_iter().map(|(slot, permit)| {
                let (index, action) = &prepared[slot];
                let this = &*self;
                let ctx = &ctx;
                async move {
                    // A permit does not start an action: the approval or the
                    // wait for a free slot may have outlasted the Run's turn.
                    if let Some(reason) = this.halted() {
                        this.file(
                            *index,
                            Observation::deferred(action.action.clone(), reason.as_str()),
                        );
                        return Some(reason);
                    }
                    // Stands unless the action gets to report.
                    this.file(*index, Observation::interrupted(action.action.clone()));
                    let observation = this.execute(ctx, action, permit, group_deadline).await;
                    this.file(*index, observation);
                    None
                }
            });
            let unstarted: Vec<BoundaryReason> = stream::iter(runs)
                .buffered(self.rt.config.max_parallel_actions)
                .filter_map(std::future::ready)
                .collect()
                .await;
            self.state.tool_calls -= unstarted.len() as u32;
            self.refund(unstarted.len());
            stopping = stopping.or(unstarted.first().copied());
            self.emitter.transition(AgentState::ActionValidating)?;
        }

        self.state.close_batch(self.emitter, &self.input.run_id)?;
        if self
            .state
            .batches
            .last()
            .is_some_and(|batch| batch.observations.iter().any(|observation| !observation.ok))
        {
            self.allow_silent_completion = false;
        }
        if let Some(reason) = stopping {
            return Err(stop(reason));
        }
        self.emitter.transition(AgentState::Thinking)
    }

    /// Clears one action to run, asking the user if the mode requires it. A
    /// reason to stop comes first, and a request to yield ends the wait for
    /// the user: accepted input does not wait behind an approval.
    async fn authorize(
        &mut self,
        ctx: &ActionContext,
        action: &PreparedAction,
    ) -> Result<Result<ExecutionPermit, AgentError>, BoundaryReason> {
        if let Some(reason) = self.halted() {
            return Err(reason);
        }
        let asked = Instant::now();
        let verdict = tokio::select! {
            biased;
            verdict = self.rt.permissions.authorize(ctx, action) => Ok(verdict),
            reason = self.yielding() => Err(reason),
        };
        if self.rt.permissions.needs_confirmation(action) {
            self.extend(asked.elapsed());
        }
        verdict
    }

    /// Resolves once the owner asks the Run to yield.
    async fn yielding(&self) -> BoundaryReason {
        loop {
            if let Some(reason) = self.hooks.yield_requested() {
                return reason;
            }
            tokio::time::sleep(YIELD_POLL).await;
        }
    }

    /// Returns reserved shared tool calls that will never start.
    fn refund(&self, count: usize) {
        if let Some(budget) = &self.rt.shared_budget {
            budget.refund_tool_calls(count as u32);
        }
    }

    async fn execute(
        &self,
        ctx: &ActionContext,
        prepared: &PreparedAction,
        permit: ExecutionPermit,
        group_deadline: Option<Instant>,
    ) -> Observation {
        let action = &prepared.action;
        self.emitter.emit(EventKind::ActionStarted {
            action_id: action.id.clone(),
            name: action.name.clone(),
            risk: prepared.risk,
        });
        let started = Instant::now();
        // A deadline declared by the tool replaces both default limits.
        let (own, batch) = match prepared.timeout {
            ActionTimeout::After(declared) => (Some(started + declared), None),
            ActionTimeout::Unlimited => (None, None),
            ActionTimeout::Default => (
                self.rt.config.action_timeout.map(|d| started + d),
                group_deadline,
            ),
        };
        let limit = earliest([
            (own, ErrorCode::ActionTimeout),
            (batch, ErrorCode::BatchTimeout),
            (self.deadline, ErrorCode::RunTimeout),
            (self.shared_deadline(), ErrorCode::RunTimeout),
        ]);
        let execution = self.rt.executor.execute(ctx, prepared, permit);
        let outcome = match limit {
            None => Ok(execution.await),
            Some((at, code)) => timeout_at(at, execution).await.map_err(|_| code),
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let observation = match outcome {
            Ok(outcome) => Observation::executed(action.clone(), outcome, elapsed_ms),
            Err(code) => Observation::timed_out(action.clone(), code, elapsed_ms),
        };
        self.emitter.emit(EventKind::ActionFinished {
            action_id: action.id.clone(),
            ok: observation.ok,
            elapsed_ms,
        });
        observation
    }

    async fn ask_user(
        &mut self,
        said: String,
        question: String,
        options: Vec<QuestionOption>,
        context: Option<ProviderContext>,
    ) -> Step {
        self.allow_silent_completion = false;
        validate_question(&question, &options)
            .map_err(|message| Exit::Error(AgentError::new(ErrorCode::InvalidDecision, message)))?;
        let text = format_question(&after(&said, &question), &options);
        self.commit(Message::assistant(text).with_provider_context(context));
        // Input that is already waiting takes the place of the answer.
        if let Some(reason) = self.hooks.question_preempted() {
            return Err(boundary(reason));
        }
        self.emitter.transition(AgentState::WaitingForUser)?;
        let prompt_id = new_id("prompt");
        self.emitter.emit(EventKind::UserInputRequested {
            prompt_id: prompt_id.clone(),
            question,
            options,
        });
        let asked = Instant::now();
        let text = loop {
            match self.answers.recv().await {
                Some(answer) if answer.prompt_id == prompt_id => break answer.text,
                Some(_) => continue,
                None => {
                    return Err(Exit::Error(AgentError::new(
                        ErrorCode::Internal,
                        "nobody is left to answer the question",
                    )))
                }
            }
        };
        self.extend(asked.elapsed());
        self.emitter
            .emit(EventKind::UserInputReceived { prompt_id });
        self.commit(Message::user(text));
        self.state.iterations.push(String::new());
        self.emitter.transition(AgentState::Thinking)
    }

    async fn complete(
        &mut self,
        said: String,
        final_answer: String,
        claim: CompletionClaim,
        context: Option<ProviderContext>,
        silent: bool,
    ) -> Step {
        // Keep the model's record even if the completion gate is cancelled.
        if silent {
            let mut record = Message::assistant(after(&said, &final_answer));
            record.control = Some(ControlKind::HeartbeatQuiet);
            self.commit(record);
        }
        let undelivered = self.rt.process_inbox.pending_count() > 0
            || self
                .rt
                .inbox
                .as_ref()
                .is_some_and(|inbox| inbox.pending_count() > 0);
        if undelivered {
            // The answer predates the news: the model decides again once it
            // has read them.
            if !silent {
                self.keep(said, context);
            }
            return Ok(());
        }
        let ctx = GateContext {
            run_id: &self.input.run_id,
            criteria: &self.input.criteria,
            evidence: &self.state.evidence,
        };
        let verdict = self.bounded(self.rt.gate.validate(ctx, &claim)).await?;
        if silent
            && (self.rt.process_inbox.pending_count() > 0
                || self
                    .rt
                    .inbox
                    .as_ref()
                    .is_some_and(|inbox| inbox.pending_count() > 0))
        {
            return Ok(());
        }
        match verdict {
            Ok(()) => {
                if !silent {
                    self.commit(
                        Message::assistant(after(&said, &final_answer))
                            .with_provider_context(context),
                    );
                }
                Err(Exit::Final {
                    final_answer,
                    summary: claim.summary,
                })
            }
            Err(reasons) => {
                self.state.completion_rejections += 1;
                self.emitter.emit(EventKind::CompletionRejected {
                    reasons: reasons.clone(),
                });
                // An answer that was turned down is never said.
                if !silent {
                    self.keep(said, context);
                }
                let feedback = json!({"type": "completion_rejected", "reasons": reasons});
                self.commit(Message::control(
                    ControlKind::CompletionRejected,
                    feedback.to_string(),
                ));
                self.state
                    .iterations
                    .push(rejection_fingerprint(&claim, &reasons));
                Ok(())
            }
        }
    }
}
