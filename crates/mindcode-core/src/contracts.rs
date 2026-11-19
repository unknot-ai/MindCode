//! Extension points the runtime calls into.

use crate::{
    AcceptanceCriterion, ActionContext, ActionRequest, AgentDecision, AgentError, CompletionClaim,
    Evidence, ExecOutcome, ExecutionPermit, Message, PreparedAction, Usage,
};
use async_trait::async_trait;

pub struct ReasonRequest<'a> {
    pub run_id: &'a str,
    pub step: u32,
    pub messages: &'a [Message],
    pub criteria: &'a [AcceptanceCriterion],
    /// Granted by the host for a default heartbeat, never inferred from text.
    pub allow_silent_completion: bool,
    /// Receives streamed answer text as it arrives.
    pub on_text: &'a (dyn Fn(&str) + Send + Sync),
}

/// Turns the current context into the next decision. The runtime cancels a
/// call by dropping its future.
#[async_trait]
pub trait Reasoner: Send + Sync {
    /// Estimates the complete input, including any tools added for these criteria.
    fn estimate_tokens(&self, messages: &[Message], _criteria: &[AcceptanceCriterion]) -> u64 {
        estimate_message_tokens(messages)
    }

    async fn decide(&self, request: ReasonRequest<'_>) -> Result<AgentDecision, AgentError>;
}

/// Rough message size before a provider has reported its actual token count.
pub fn estimate_message_tokens(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|message| 4 + serde_json::to_vec(message).map_or(0, |json| json.len() as u64) / 4)
        .sum()
}

#[async_trait]
pub trait ActionExecutor: Send + Sync {
    /// Validates the action and assesses risk without side effects.
    fn prepare(
        &self,
        ctx: &ActionContext,
        action: &ActionRequest,
    ) -> Result<PreparedAction, AgentError>;

    /// Runs a prepared action. Failures are reported through the outcome.
    async fn execute(
        &self,
        ctx: &ActionContext,
        prepared: &PreparedAction,
        permit: ExecutionPermit,
    ) -> ExecOutcome;
}

pub struct GateContext<'a> {
    pub run_id: &'a str,
    pub criteria: &'a [AcceptanceCriterion],
    pub evidence: &'a [Evidence],
}

/// The only way a Run reaches `Final`.
#[async_trait]
pub trait CompletionGate: Send + Sync {
    /// `Err` carries the reasons fed back to the model.
    async fn validate(
        &self,
        ctx: GateContext<'_>,
        claim: &CompletionClaim,
    ) -> Result<(), Vec<String>>;
}

/// How the conversation is presented to the compaction model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummaryStrategy {
    InContext,
    Standalone,
}

/// The content and usage of one compaction request.
#[derive(Clone, Debug)]
pub struct SummaryResult {
    /// Invalid completed responses retain their reported usage.
    pub content: Result<String, AgentError>,
    pub usage: Usage,
}

#[async_trait]
pub trait Summarizer: Send + Sync {
    async fn summarize(
        &self,
        messages: &[Message],
        max_output_tokens: u64,
        strategy: SummaryStrategy,
    ) -> Result<SummaryResult, AgentError>;
}
