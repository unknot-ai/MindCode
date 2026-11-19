//! Task state machine. A task is one user request and may span several Runs.
//! Transitions are pure: they decide, the session performs the I/O.

use crate::{BoundaryReason, RunOutcome, RunReport};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskStatus {
    Running,
    WaitingInput,
    /// Stopped at a boundary; continues only after an explicit resume.
    PausedDecision,
    /// The agent finished its turn; a later process result may start a follow-up Run.
    Completed,
    FailedRuntime,
    Cancelled,
    Abandoned,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::FailedRuntime | Self::Cancelled | Self::Abandoned
        )
    }
}

/// Budget granted for one authorization epoch of a task.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskBudgetLimits {
    /// Start follow-up Runs without asking while the budget lasts.
    pub auto_continue: bool,
    pub max_steps: Option<u32>,
    pub max_tool_calls: Option<u32>,
    pub max_runs: Option<u32>,
    pub max_runtime_s: Option<f64>,
}

impl TaskBudgetLimits {
    pub fn validate(&self) -> Result<(), String> {
        if [self.max_steps, self.max_tool_calls, self.max_runs].contains(&Some(0)) {
            return Err("task budget limits must be positive".into());
        }
        if self
            .max_runtime_s
            .is_some_and(|s| !s.is_finite() || s <= 0.0)
        {
            return Err("max_runtime_s must be positive and finite".into());
        }
        let unlimited = self.max_steps.is_none()
            && self.max_tool_calls.is_none()
            && self.max_runs.is_none()
            && self.max_runtime_s.is_none();
        if self.auto_continue && unlimited {
            return Err("auto_continue requires at least one finite task budget".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskUsage {
    pub steps: u32,
    pub tool_calls: u32,
    pub runtime_s: f64,
    pub runs: u32,
}

impl TaskUsage {
    pub fn add(&self, report: &RunReport) -> Self {
        Self {
            steps: self.steps + report.model_decisions,
            tool_calls: self.tool_calls + report.tool_calls,
            runtime_s: self.runtime_s + report.runtime_s,
            runs: self.runs + 1,
        }
    }

    pub fn exhausted(&self, limits: &TaskBudgetLimits) -> bool {
        limits.max_steps.is_some_and(|max| self.steps >= max)
            || limits
                .max_tool_calls
                .is_some_and(|max| self.tool_calls >= max)
            || limits
                .max_runtime_s
                .is_some_and(|max| self.runtime_s >= max)
            || limits.max_runs.is_some_and(|max| self.runs >= max)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task_id: String,
    pub status: TaskStatus,
    pub reason: String,
    /// Incremented by every explicit resume; epoch usage restarts with it.
    pub epoch_id: u32,
    pub epoch_usage: TaskUsage,
    pub lifetime_usage: TaskUsage,
    pub budget: TaskBudgetLimits,
    pub last_run_id: Option<String>,
    pub checkpoint_id: Option<String>,
}

impl TaskSnapshot {
    pub fn new(task_id: impl Into<String>, budget: TaskBudgetLimits) -> Self {
        Self {
            task_id: task_id.into(),
            status: TaskStatus::Running,
            reason: "STARTED".into(),
            epoch_id: 1,
            epoch_usage: TaskUsage::default(),
            lifetime_usage: TaskUsage::default(),
            budget,
            last_run_id: None,
            checkpoint_id: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskEvent {
    RunEnded,
    /// A Run ended while steering input was waiting to be delivered.
    SteeringRunEnded,
    SteeringStartFailed,
    InputRequired,
    InputReceived,
    /// A background process finished after the previous Run completed.
    ProcessResult,
    Resume,
    Cancel,
    Abandon,
    CompactionFailed,
    ContextCapacityExceeded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskTransition {
    pub status: TaskStatus,
    pub reason: &'static str,
    /// Start another Run of the same task right away.
    pub continue_run: bool,
}

impl TaskTransition {
    fn to(status: TaskStatus, reason: &'static str) -> Self {
        Self {
            status,
            reason,
            continue_run: false,
        }
    }
}

fn is_resource_boundary(reason: Option<BoundaryReason>) -> bool {
    matches!(
        reason,
        Some(
            BoundaryReason::RunTimeout | BoundaryReason::SharedBudget | BoundaryReason::StepTimeout
        )
    )
}

/// Applies one already-linearized event to a task.
pub fn transition(
    task: &TaskSnapshot,
    event: TaskEvent,
    report: Option<&RunReport>,
) -> Result<TaskTransition, String> {
    use TaskStatus::*;
    let status = task.status;
    if event == TaskEvent::ProcessResult && status == Completed {
        return Ok(if task.epoch_usage.exhausted(&task.budget) {
            TaskTransition::to(PausedDecision, "RESOURCE_LIMIT")
        } else {
            TaskTransition {
                status: Running,
                reason: "PROCESS_RESULT",
                continue_run: true,
            }
        });
    }
    if status.is_terminal() {
        return Err("a terminal task accepts no further transitions".into());
    }
    let require = |expected: TaskStatus, to: TaskStatus, reason: &'static str| {
        if status == expected {
            Ok(TaskTransition::to(to, reason))
        } else {
            Err(format!(
                "{event:?} requires task status {expected:?}, got {status:?}"
            ))
        }
    };
    match event {
        TaskEvent::Cancel => return Ok(TaskTransition::to(Cancelled, "USER_CANCELLED")),
        TaskEvent::CompactionFailed => {
            return require(Running, PausedDecision, "CONTEXT_COMPACTION_FAILED")
        }
        TaskEvent::ContextCapacityExceeded => {
            return require(Running, FailedRuntime, "CONTEXT_LENGTH_EXCEEDED")
        }
        TaskEvent::SteeringStartFailed => {
            return require(Running, FailedRuntime, "STEERING_RUN_START_FAILED")
        }
        TaskEvent::Abandon => return require(PausedDecision, Abandoned, "USER_ABANDONED"),
        TaskEvent::Resume => return require(PausedDecision, Running, "USER_RESUMED"),
        TaskEvent::InputRequired => return require(Running, WaitingInput, "INPUT_REQUIRED"),
        TaskEvent::InputReceived => return require(WaitingInput, Running, "INPUT_RECEIVED"),
        TaskEvent::ProcessResult => {
            return Err("only a completed task accepts a process result".into())
        }
        TaskEvent::RunEnded | TaskEvent::SteeringRunEnded => {}
    }
    let report = report.ok_or("a run-ended event must carry a RunReport")?;
    if !matches!(status, Running | WaitingInput) {
        return Err("no active Run to end".into());
    }
    let exhausted = task.epoch_usage.add(report).exhausted(&task.budget);
    let boundary = report.boundary_reason;

    if event == TaskEvent::SteeringRunEnded {
        if report.outcome == RunOutcome::Cancelled {
            return Ok(TaskTransition::to(Cancelled, "RUN_CANCELLED"));
        }
        if report.runtime_error || report.outcome == RunOutcome::Error {
            return Ok(TaskTransition::to(FailedRuntime, "RUNTIME_ERROR"));
        }
        if report.suspected_loop {
            return Ok(TaskTransition::to(PausedDecision, "SUSPECTED_LOOP"));
        }
        if is_resource_boundary(boundary) || exhausted {
            return Ok(TaskTransition::to(PausedDecision, "RESOURCE_LIMIT"));
        }
        let deliverable = matches!(
            boundary,
            Some(
                BoundaryReason::MaxSteps
                    | BoundaryReason::MaxToolCalls
                    | BoundaryReason::TaskSteering
                    | BoundaryReason::ContextPressure
            )
        );
        if report.outcome == RunOutcome::Final || deliverable {
            return Ok(TaskTransition {
                status: Running,
                reason: "STEERING_ACCEPTED",
                continue_run: true,
            });
        }
    }

    if report.outcome == RunOutcome::Cancelled {
        return Ok(TaskTransition::to(Cancelled, "RUN_CANCELLED"));
    }
    if report.outcome == RunOutcome::Final {
        return Ok(TaskTransition::to(Completed, "COMPLETE"));
    }
    if report.runtime_error || report.outcome == RunOutcome::Error {
        return Ok(TaskTransition::to(FailedRuntime, "RUNTIME_ERROR"));
    }
    if report.checkpoint_id.is_none() {
        return Ok(TaskTransition::to(FailedRuntime, "MISSING_CHECKPOINT"));
    }
    if report.suspected_loop {
        return Ok(TaskTransition::to(PausedDecision, "SUSPECTED_LOOP"));
    }
    if is_resource_boundary(boundary) || exhausted {
        return Ok(TaskTransition::to(PausedDecision, "RESOURCE_LIMIT"));
    }
    // Compaction continues the current execution segment with its remaining
    // Run allowance. Other boundaries still need permission for another Run.
    if !task.budget.auto_continue && boundary != Some(BoundaryReason::ContextPressure) {
        return Ok(TaskTransition::to(PausedDecision, "DECISION_REQUIRED"));
    }
    if !matches!(
        boundary,
        Some(
            BoundaryReason::MaxSteps
                | BoundaryReason::MaxToolCalls
                | BoundaryReason::ContextPressure
        )
    ) {
        return Ok(TaskTransition::to(PausedDecision, "UNKNOWN"));
    }
    Ok(TaskTransition {
        status: Running,
        reason: "CONTINUE",
        continue_run: true,
    })
}

#[cfg(test)]
mod tests {
    use super::TaskStatus::*;
    use super::*;

    fn auto_budget() -> TaskBudgetLimits {
        TaskBudgetLimits {
            auto_continue: true,
            max_steps: Some(100),
            ..Default::default()
        }
    }

    fn task(budget: TaskBudgetLimits) -> TaskSnapshot {
        TaskSnapshot::new("t1", budget)
    }

    fn report(outcome: RunOutcome, boundary: Option<BoundaryReason>) -> RunReport {
        RunReport {
            run_id: "r1".into(),
            outcome,
            model_decisions: 1,
            tool_calls: 0,
            successful_actions: 0,
            failed_actions: 0,
            completion_rejections: 0,
            runtime_s: 1.0,
            suspected_loop: false,
            boundary_reason: boundary,
            checkpoint_id: boundary.map(|_| "cp1".to_string()),
            runtime_error: false,
        }
    }

    fn run_ended(task: &TaskSnapshot, report: &RunReport) -> TaskTransition {
        transition(task, TaskEvent::RunEnded, Some(report)).unwrap()
    }

    #[test]
    fn budget_validation() {
        assert!(TaskBudgetLimits::default().validate().is_ok());
        assert!(auto_budget().validate().is_ok());
        let unlimited_auto = TaskBudgetLimits {
            auto_continue: true,
            ..Default::default()
        };
        assert!(unlimited_auto.validate().is_err());
        let zero = TaskBudgetLimits {
            max_runs: Some(0),
            ..Default::default()
        };
        assert!(zero.validate().is_err());
    }

    #[test]
    fn process_results_only_wake_completed_tasks_with_budget_left() {
        let mut completed = task(auto_budget());
        completed.status = Completed;
        let change = transition(&completed, TaskEvent::ProcessResult, None).unwrap();
        assert_eq!(change.status, Running);
        assert!(change.continue_run);
        completed.epoch_usage.steps = completed.budget.max_steps.unwrap();
        let limited = transition(&completed, TaskEvent::ProcessResult, None).unwrap();
        assert_eq!(limited.status, PausedDecision);
        assert!(!limited.continue_run);
        for status in [
            Running,
            WaitingInput,
            PausedDecision,
            Cancelled,
            Abandoned,
            FailedRuntime,
        ] {
            completed.status = status;
            assert!(transition(&completed, TaskEvent::ProcessResult, None).is_err());
        }
    }

    #[test]
    fn simple_transitions_and_their_preconditions() {
        let running = task(auto_budget());
        let step = |task: &TaskSnapshot, event| transition(task, event, None);
        assert_eq!(step(&running, TaskEvent::Cancel).unwrap().status, Cancelled);
        assert_eq!(
            step(&running, TaskEvent::InputRequired).unwrap().status,
            WaitingInput
        );
        assert_eq!(
            step(&running, TaskEvent::CompactionFailed).unwrap().status,
            PausedDecision
        );
        assert_eq!(
            step(&running, TaskEvent::ContextCapacityExceeded)
                .unwrap()
                .status,
            FailedRuntime
        );
        assert!(step(&running, TaskEvent::Resume).is_err());
        assert!(step(&running, TaskEvent::Abandon).is_err());
        assert!(step(&running, TaskEvent::InputReceived).is_err());

        let mut waiting = running.clone();
        waiting.status = WaitingInput;
        assert_eq!(
            step(&waiting, TaskEvent::InputReceived).unwrap().status,
            Running
        );
        assert_eq!(step(&waiting, TaskEvent::Cancel).unwrap().status, Cancelled);

        let mut paused = running.clone();
        paused.status = PausedDecision;
        assert_eq!(step(&paused, TaskEvent::Resume).unwrap().status, Running);
        assert_eq!(step(&paused, TaskEvent::Abandon).unwrap().status, Abandoned);

        let mut done = running;
        done.status = Completed;
        assert!(step(&done, TaskEvent::Cancel).is_err());
    }

    #[test]
    fn run_ended_requires_report_and_active_run() {
        let running = task(auto_budget());
        assert!(transition(&running, TaskEvent::RunEnded, None).is_err());
        let mut paused = running;
        paused.status = PausedDecision;
        let r = report(RunOutcome::Final, None);
        assert!(transition(&paused, TaskEvent::RunEnded, Some(&r)).is_err());
    }

    #[test]
    fn run_ended_decision_order() {
        let t = task(auto_budget());

        // 1. cancelled wins over everything
        let mut r = report(RunOutcome::Cancelled, None);
        r.runtime_error = true;
        assert_eq!(run_ended(&t, &r).status, Cancelled);

        // 2. final completes
        let r = report(RunOutcome::Final, None);
        assert_eq!(run_ended(&t, &r).reason, "COMPLETE");

        // 3. runtime error fails, also for a partial outcome
        let r = report(RunOutcome::Error, None);
        assert_eq!(run_ended(&t, &r).reason, "RUNTIME_ERROR");
        let mut r = report(RunOutcome::Partial, Some(BoundaryReason::MaxSteps));
        r.runtime_error = true;
        assert_eq!(run_ended(&t, &r).reason, "RUNTIME_ERROR");

        // 4. partial without checkpoint is a failure
        let mut r = report(RunOutcome::Partial, Some(BoundaryReason::MaxSteps));
        r.checkpoint_id = None;
        assert_eq!(run_ended(&t, &r).reason, "MISSING_CHECKPOINT");

        // 5. suspected loop pauses before resource checks
        let mut r = report(RunOutcome::Partial, Some(BoundaryReason::RunTimeout));
        r.suspected_loop = true;
        assert_eq!(run_ended(&t, &r).reason, "SUSPECTED_LOOP");

        // 6. resource boundaries pause
        for boundary in [
            BoundaryReason::RunTimeout,
            BoundaryReason::SharedBudget,
            BoundaryReason::StepTimeout,
        ] {
            let r = report(RunOutcome::Partial, Some(boundary));
            let next = run_ended(&t, &r);
            assert_eq!(
                (next.status, next.reason),
                (PausedDecision, "RESOURCE_LIMIT")
            );
        }

        // 7. epoch budget exhausted by this report pauses
        let mut tight = task(TaskBudgetLimits {
            auto_continue: true,
            max_steps: Some(3),
            ..Default::default()
        });
        tight.epoch_usage.steps = 2;
        let r = report(RunOutcome::Partial, Some(BoundaryReason::MaxSteps));
        assert_eq!(run_ended(&tight, &r).reason, "RESOURCE_LIMIT");

        // 8. without auto_continue the user decides
        let manual = task(TaskBudgetLimits::default());
        let r = report(RunOutcome::Partial, Some(BoundaryReason::MaxSteps));
        assert_eq!(run_ended(&manual, &r).reason, "DECISION_REQUIRED");

        // 9. boundaries that are not plain budget yields are not auto-continued
        let r = report(RunOutcome::Partial, Some(BoundaryReason::TaskSteering));
        assert_eq!(run_ended(&t, &r).reason, "UNKNOWN");

        // 10. otherwise continue
        for boundary in [
            BoundaryReason::MaxSteps,
            BoundaryReason::MaxToolCalls,
            BoundaryReason::ContextPressure,
        ] {
            let r = report(RunOutcome::Partial, Some(boundary));
            let next = run_ended(&t, &r);
            assert_eq!((next.status, next.continue_run), (Running, true));
        }
    }

    #[test]
    fn steering_run_ended_delivers_without_auto_continue() {
        let manual = task(TaskBudgetLimits::default());
        let steer = |task: &TaskSnapshot, report: &RunReport| {
            transition(task, TaskEvent::SteeringRunEnded, Some(report)).unwrap()
        };

        for report in [
            report(RunOutcome::Final, None),
            report(RunOutcome::Partial, Some(BoundaryReason::TaskSteering)),
            report(RunOutcome::Partial, Some(BoundaryReason::MaxSteps)),
        ] {
            let next = steer(&manual, &report);
            assert_eq!(next.reason, "STEERING_ACCEPTED");
            assert!(next.continue_run);
        }

        // Compaction retains the interrupted segment's allowance.
        let r = report(RunOutcome::Partial, Some(BoundaryReason::ContextPressure));
        assert!(steer(&manual, &r).continue_run);
        assert!(steer(&task(auto_budget()), &r).continue_run);

        let r = report(RunOutcome::Cancelled, None);
        assert_eq!(steer(&manual, &r).status, Cancelled);
        let r = report(RunOutcome::Error, None);
        assert_eq!(steer(&manual, &r).status, FailedRuntime);
        let r = report(RunOutcome::Partial, Some(BoundaryReason::RunTimeout));
        assert_eq!(steer(&manual, &r).reason, "RESOURCE_LIMIT");
        let mut r = report(RunOutcome::Partial, Some(BoundaryReason::TaskSteering));
        r.suspected_loop = true;
        assert_eq!(steer(&manual, &r).reason, "SUSPECTED_LOOP");
    }

    #[test]
    fn compaction_continues_without_granting_more_task_resources() {
        let manual = task(TaskBudgetLimits::default());
        let r = report(RunOutcome::Partial, Some(BoundaryReason::ContextPressure));
        let next = run_ended(&manual, &r);
        assert_eq!((next.status, next.continue_run), (Running, true));

        for budget in [
            TaskBudgetLimits {
                max_runs: Some(1),
                ..Default::default()
            },
            TaskBudgetLimits {
                max_steps: Some(r.model_decisions),
                ..Default::default()
            },
            TaskBudgetLimits {
                max_runtime_s: Some(r.runtime_s),
                ..Default::default()
            },
        ] {
            let limited = task(budget);
            for event in [TaskEvent::RunEnded, TaskEvent::SteeringRunEnded] {
                let next = transition(&limited, event, Some(&r)).unwrap();
                assert_eq!(next.status, PausedDecision);
                assert_eq!(next.reason, "RESOURCE_LIMIT");
                assert!(!next.continue_run);
            }
        }

        let ordinary = report(RunOutcome::Partial, Some(BoundaryReason::MaxSteps));
        assert!(!run_ended(&manual, &ordinary).continue_run);
    }

    #[test]
    fn usage_accumulates_and_detects_exhaustion() {
        let r = report(RunOutcome::Partial, Some(BoundaryReason::MaxSteps));
        let usage = TaskUsage::default().add(&r).add(&r);
        assert_eq!((usage.steps, usage.runs), (2, 2));
        let limits = TaskBudgetLimits {
            max_runs: Some(2),
            ..Default::default()
        };
        assert!(usage.exhausted(&limits));
        assert!(!usage.exhausted(&TaskBudgetLimits::default()));
    }
}
