use mindcode_core::{new_id, AcceptanceCriterion, Message, RunResult};
use std::time::Duration;
use tokio::time::Instant;

/// Limits of a single Run.
#[derive(Clone, Debug, PartialEq)]
pub struct RunConfig {
    pub max_steps: u32,
    pub max_tool_calls: Option<u32>,
    /// Bounds each reasoning and completion-gate call.
    pub step_timeout: Option<Duration>,
    /// Absolute wall-clock limit measured from Run start.
    pub total_timeout: Option<Duration>,
    pub max_parallel_actions: usize,
    /// Per action, measured from its actual start.
    pub action_timeout: Option<Duration>,
    /// Bounds one group of actions that run concurrently, queueing included.
    pub batch_timeout: Option<Duration>,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            max_steps: 8,
            max_tool_calls: None,
            step_timeout: Some(Duration::from_secs(60)),
            total_timeout: Some(Duration::from_secs(300)),
            max_parallel_actions: 4,
            action_timeout: Some(Duration::from_secs(60)),
            batch_timeout: Some(Duration::from_secs(120)),
        }
    }
}

impl RunConfig {
    /// The effective allowance for a fresh execution segment. A compaction
    /// successor carries the unspent portion instead of starting it anew.
    pub fn allowance(&self, remaining: TaskRemaining) -> RunAllowance {
        RunAllowance {
            steps: self.max_steps.min(remaining.steps.unwrap_or(u32::MAX)),
            tool_calls: tighter(self.max_tool_calls, remaining.tool_calls),
            deadline: tighter(self.total_timeout, remaining.runtime)
                .map(|duration| Instant::now() + duration),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.max_steps == 0 {
            return Err("max_steps must be positive".into());
        }
        if self.max_tool_calls == Some(0) {
            return Err("max_tool_calls must be positive".into());
        }
        if self.max_parallel_actions == 0 {
            return Err("max_parallel_actions must be positive".into());
        }
        let timeouts = [
            ("step_timeout", self.step_timeout),
            ("total_timeout", self.total_timeout),
            ("action_timeout", self.action_timeout),
            ("batch_timeout", self.batch_timeout),
        ];
        for (name, value) in timeouts {
            if value.is_some_and(|d| d.is_zero()) {
                return Err(format!("{name} must be positive"));
            }
        }
        Ok(())
    }
}

/// What is left of the task's epoch budget; tightens the Run's own limits.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TaskRemaining {
    pub steps: Option<u32>,
    pub tool_calls: Option<u32>,
    pub runtime: Option<Duration>,
}

fn tighter<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The unspent part of an execution segment split by context compaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunAllowance {
    pub steps: u32,
    pub tool_calls: Option<u32>,
    pub deadline: Option<Instant>,
}

impl RunAllowance {
    /// A supplied continuation can only make the current limits stricter.
    pub fn tighten(self, other: Self) -> Self {
        Self {
            steps: self.steps.min(other.steps),
            tool_calls: tighter(self.tool_calls, other.tool_calls),
            deadline: tighter(self.deadline, other.deadline),
        }
    }

    pub fn remaining_after(self, result: &RunResult) -> Self {
        Self {
            steps: self.steps.saturating_sub(result.steps),
            tool_calls: self
                .tool_calls
                .map(|limit| limit.saturating_sub(result.tool_calls)),
            // User waits already extend the live Run deadline; preserve that
            // extension when its context is compacted before the next Run.
            deadline: self.deadline.map(|at| at + result.waited),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RunInput {
    pub run_id: String,
    pub session_id: Option<String>,
    pub task_id: Option<String>,
    pub agent_id: String,
    /// Complete model context, including the input that starts this Run.
    pub messages: Vec<Message>,
    pub criteria: Vec<AcceptanceCriterion>,
    /// Only the owning session may grant quiet completion of a default heartbeat.
    pub allow_silent_completion: bool,
    pub remaining: TaskRemaining,
    /// Set only when continuing the same execution segment after compaction.
    pub allowance: Option<RunAllowance>,
}

impl RunInput {
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            run_id: new_id("run"),
            session_id: None,
            task_id: None,
            agent_id: "default_agent".into(),
            messages,
            criteria: Vec::new(),
            allow_silent_completion: false,
            remaining: TaskRemaining::default(),
            allowance: None,
        }
    }
}
