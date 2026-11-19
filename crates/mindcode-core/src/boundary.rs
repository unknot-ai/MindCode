use crate::{AgentError, AgentState, Evidence, Message, ObservationBatch, Usage};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Why a Run stopped before the task was finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryReason {
    NoProgress,
    MaxSteps,
    MaxToolCalls,
    StepTimeout,
    RunTimeout,
    TaskSteering,
    SharedBudget,
    ContextPressure,
}

impl BoundaryReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoProgress => "no_progress",
            Self::MaxSteps => "max_steps",
            Self::MaxToolCalls => "max_tool_calls",
            Self::StepTimeout => "step_timeout",
            Self::RunTimeout => "run_timeout",
            Self::TaskSteering => "task_steering",
            Self::SharedBudget => "shared_budget",
            Self::ContextPressure => "context_pressure",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionBoundary {
    pub reason: BoundaryReason,
    #[serde(default)]
    pub suspected_loop: bool,
}

/// Hand-over record from a Run that stopped at a boundary to its successor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuationCheckpoint {
    pub id: String,
    pub source_run_id: String,
    pub step_index: u32,
    pub completed_action_ids: Vec<String>,
    pub evidence_ids: Vec<String>,
    pub boundary: ExecutionBoundary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    Final,
    /// Stopped at a recoverable boundary; carries a checkpoint.
    Partial,
    Error,
    Cancelled,
}

/// Everything a finished Run hands back to its caller.
#[derive(Clone, Debug)]
pub struct RunResult {
    pub run_id: String,
    pub state: AgentState,
    pub outcome: RunOutcome,
    pub final_answer: Option<String>,
    pub error: Option<AgentError>,
    /// Model decisions made in this Run.
    pub steps: u32,
    /// Actions that actually started.
    pub tool_calls: u32,
    pub completion_rejections: u32,
    pub usage: Usage,
    /// Messages this Run committed to the context, in order.
    pub messages: Vec<Message>,
    pub observation_batches: Vec<ObservationBatch>,
    pub evidence: Vec<Evidence>,
    /// Loop-detection fingerprint per iteration; empty string breaks a sequence.
    pub iterations: Vec<String>,
    pub boundary: Option<ExecutionBoundary>,
    pub checkpoint: Option<ContinuationCheckpoint>,
    pub elapsed: Duration,
    /// User question and approval waits excluded from `elapsed`.
    pub waited: Duration,
}
