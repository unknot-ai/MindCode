//! Domain model of the loop agent: plain data and pure functions, no runtime.

pub mod action;
pub mod boundary;
pub mod contracts;
pub mod decision;
pub mod error;
pub mod event;
pub mod id;
pub mod message;
pub mod observation;
pub mod question;
pub mod run_report;
pub mod state;
pub mod task;

pub use action::{
    ActionBatch, ActionContext, ActionRequest, ActionTimeout, ExecutionPermit, FileIntent, FileOp,
    PreparedAction, Risk, ToolSpec,
};
pub use boundary::{
    BoundaryReason, ContinuationCheckpoint, ExecutionBoundary, RunOutcome, RunResult,
};
pub use contracts::{
    estimate_message_tokens, ActionExecutor, CompletionGate, GateContext, ReasonRequest, Reasoner,
    Summarizer, SummaryResult, SummaryStrategy,
};
pub use decision::{AcceptanceCriterion, AgentDecision, CompletionClaim, Decision, Usage};
pub use error::{AgentError, ErrorCode};
pub use event::{AgentEvent, EventKind};
pub use id::{new_id, now_ms};
pub use message::{ControlKind, Message, ProviderContext, Role, ToolCall};
pub use observation::{Evidence, ExecOutcome, ExecutionStatus, Observation, ObservationBatch};
pub use question::{format_question, validate_question, validate_question_options, QuestionOption};
pub use run_report::{build_run_report, repeated_iteration_pattern, RunHistory, RunReport};
pub use state::{AgentState, StateMachine};
pub use task::{
    transition, TaskBudgetLimits, TaskEvent, TaskSnapshot, TaskStatus, TaskTransition, TaskUsage,
};
