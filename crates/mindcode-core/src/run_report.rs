//! Usage accounting and loop detection over finished Runs.

use crate::{
    BoundaryReason, CompletionClaim, ErrorCode, ExecutionStatus, Observation, ObservationBatch,
    RunOutcome, RunResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;

pub const HISTORY_LIMIT: usize = 64;

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for key in keys {
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(&map[key], out);
                out.push(',');
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for item in items {
                write_canonical(item, out);
                out.push(',');
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

fn fingerprint(value: &Value) -> String {
    let mut canonical = String::new();
    write_canonical(value, &mut canonical);
    let mut hasher = DefaultHasher::new();
    hasher.write(canonical.as_bytes());
    format!("{:016x}", hasher.finish())
}

/// Identity of one action and its feedback. Volatile execution metadata that
/// tools place under the top-level `meta` key is ignored.
fn observation_fingerprint(observation: &Observation) -> Option<String> {
    if observation.status == ExecutionStatus::Deferred {
        return None;
    }
    let mut feedback = observation.result.clone();
    if let Value::Object(map) = &mut feedback {
        map.remove("meta");
    }
    let error = observation.error.as_ref();
    Some(fingerprint(&json!({
        "name": observation.action.name,
        "arguments": observation.action.arguments,
        "ok": observation.ok,
        "feedback": feedback,
        "error": error.map(|e| e.message.as_str()),
        "error_code": error.map(|e| e.code),
    })))
}

/// Fingerprint of one ACTIONS iteration. Empty when any action was deferred;
/// prefixed with `wait:` when the whole batch was silent waiting.
pub fn batch_fingerprint(batch: &ObservationBatch) -> String {
    let parts: Option<Vec<String>> = batch
        .observations
        .iter()
        .map(observation_fingerprint)
        .collect();
    let Some(parts) = parts.filter(|parts| !parts.is_empty()) else {
        return String::new();
    };
    let combined = fingerprint(&json!(parts));
    if batch.observations.iter().all(|o| o.silent_wait) {
        format!("wait:{combined}")
    } else {
        combined
    }
}

/// Fingerprint of a rejected completion claim.
pub fn rejection_fingerprint(claim: &CompletionClaim, reasons: &[String]) -> String {
    fingerprint(&json!(["complete", claim.criterion_evidence, reasons]))
}

/// Detects a repeating suffix: one iteration four times, or a pattern of two
/// or three iterations three times. Returns `(pattern length, repetitions)`.
pub fn repeated_iteration_pattern(iterations: &[String]) -> Option<(usize, usize)> {
    for (length, count) in [(1, 4), (2, 3), (3, 3)] {
        if iterations.len() < length * count {
            continue;
        }
        let suffix = &iterations[iterations.len() - length * count..];
        let pattern = &suffix[..length];
        // Unknown frames break a sequence; waiting alone is not a loop.
        if pattern.iter().any(String::is_empty) || pattern.iter().all(|p| p.starts_with("wait:")) {
            continue;
        }
        if suffix
            .iter()
            .enumerate()
            .all(|(index, item)| item == &pattern[index % length])
        {
            return Some((length, count));
        }
    }
    None
}

/// Loop-detection memory carried across the Runs of one task.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunHistory {
    pub iterations: Vec<String>,
}

impl RunHistory {
    pub fn extended(&self, iterations: &[String]) -> Self {
        let mut all = self.iterations.clone();
        all.extend_from_slice(iterations);
        let skip = all.len().saturating_sub(HISTORY_LIMIT);
        Self {
            iterations: all.split_off(skip),
        }
    }
}

/// Facts about one finished Run that drive the task state machine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    pub run_id: String,
    pub outcome: RunOutcome,
    pub model_decisions: u32,
    pub tool_calls: u32,
    pub successful_actions: u32,
    pub failed_actions: u32,
    pub completion_rejections: u32,
    pub runtime_s: f64,
    pub suspected_loop: bool,
    pub boundary_reason: Option<BoundaryReason>,
    pub checkpoint_id: Option<String>,
    pub runtime_error: bool,
}

pub fn build_run_report(result: &RunResult, history: &RunHistory) -> (RunReport, RunHistory) {
    let history = history.extended(&result.iterations);
    let (mut successful, mut failed) = (0, 0);
    for observation in result
        .observation_batches
        .iter()
        .flat_map(|batch| &batch.observations)
    {
        match (observation.status, observation.ok) {
            (ExecutionStatus::Deferred, _) => {}
            (_, true) => successful += 1,
            (_, false) => failed += 1,
        }
    }
    let boundary = result.boundary.as_ref();
    let fatal = result.error.as_ref().is_some_and(|error| {
        matches!(
            error.code,
            ErrorCode::ProviderError
                | ErrorCode::ProviderTimeout
                | ErrorCode::ContextLengthExceeded
                | ErrorCode::Internal
                | ErrorCode::InvalidDecision
        )
    });
    let report = RunReport {
        run_id: result.run_id.clone(),
        outcome: result.outcome,
        model_decisions: result.steps,
        tool_calls: result.tool_calls,
        successful_actions: successful,
        failed_actions: failed,
        completion_rejections: result.completion_rejections,
        runtime_s: result.elapsed.as_secs_f64(),
        suspected_loop: repeated_iteration_pattern(&history.iterations).is_some()
            || boundary.is_some_and(|b| b.suspected_loop),
        boundary_reason: boundary.map(|b| b.reason),
        checkpoint_id: result.checkpoint.as_ref().map(|c| c.id.clone()),
        runtime_error: result.outcome == RunOutcome::Error || fatal,
    };
    (report, history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ActionRequest, ExecOutcome};

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn observation(args: Value, result: Value) -> Observation {
        let action = ActionRequest {
            id: "a".into(),
            name: "command".into(),
            arguments: args,
            concurrency_key: None,
        };
        Observation::executed(action, ExecOutcome::ok(result), 1)
    }

    fn batch(observations: Vec<Observation>) -> ObservationBatch {
        ObservationBatch {
            batch_id: "b".into(),
            observations,
        }
    }

    #[test]
    fn single_iteration_needs_four_repetitions() {
        assert_eq!(repeated_iteration_pattern(&strings(&["a", "a", "a"])), None);
        assert_eq!(
            repeated_iteration_pattern(&strings(&["x", "a", "a", "a", "a"])),
            Some((1, 4))
        );
    }

    #[test]
    fn patterns_of_two_and_three_need_three_repetitions() {
        assert_eq!(
            repeated_iteration_pattern(&strings(&["a", "b", "a", "b", "a", "b"])),
            Some((2, 3))
        );
        assert_eq!(
            repeated_iteration_pattern(&strings(&["a", "b", "a", "b"])),
            None
        );
        assert_eq!(
            repeated_iteration_pattern(&strings(&["a", "b", "c", "a", "b", "c", "a", "b", "c"])),
            Some((3, 3))
        );
    }

    #[test]
    fn unknown_frames_and_pure_waiting_do_not_count() {
        assert_eq!(
            repeated_iteration_pattern(&strings(&["a", "a", "", "a", "a"])),
            None
        );
        assert_eq!(
            repeated_iteration_pattern(&strings(&["wait:a", "wait:a", "wait:a", "wait:a"])),
            None
        );
        // Waiting mixed with real work is still a loop.
        assert_eq!(
            repeated_iteration_pattern(&strings(&["wait:a", "b", "wait:a", "b", "wait:a", "b"])),
            Some((2, 3))
        );
    }

    #[test]
    fn fingerprint_ignores_key_order_and_meta() {
        let a = batch(vec![observation(
            json!({"x": 1, "y": 2}),
            json!({"out": "ok", "meta": {"elapsed_ms": 5}}),
        )]);
        let b = batch(vec![observation(
            json!({"y": 2, "x": 1}),
            json!({"meta": {"elapsed_ms": 99}, "out": "ok"}),
        )]);
        let c = batch(vec![observation(
            json!({"x": 1, "y": 2}),
            json!({"out": "different"}),
        )]);
        assert_eq!(batch_fingerprint(&a), batch_fingerprint(&b));
        assert_ne!(batch_fingerprint(&a), batch_fingerprint(&c));
    }

    #[test]
    fn deferred_batches_break_sequences_and_silent_waits_are_marked() {
        let action = observation(json!({}), json!({})).action;
        let deferred = batch(vec![Observation::deferred(action, "task_steering")]);
        assert_eq!(batch_fingerprint(&deferred), "");

        let mut silent = observation(json!({}), json!({"state": "running"}));
        silent.silent_wait = true;
        assert!(batch_fingerprint(&batch(vec![silent])).starts_with("wait:"));
    }

    #[test]
    fn history_is_bounded() {
        let many: Vec<String> = (0..100).map(|i| i.to_string()).collect();
        let history = RunHistory::default().extended(&many);
        assert_eq!(history.iterations.len(), HISTORY_LIMIT);
        assert_eq!(history.iterations.last().unwrap(), "99");
    }
}
