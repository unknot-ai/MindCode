use crate::{ActionRequest, AgentError, ErrorCode, Message};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Executed,
    /// Preparation or authorization failed; nothing ran.
    Rejected,
    /// Never started because the Run reached a yield point; not an error and not billed.
    Deferred,
    TimedOut,
    /// Started but cut short by cancellation; what it did is unknown.
    Interrupted,
}

/// What an executor reports for one executed action.
#[derive(Clone, Debug, PartialEq)]
pub struct ExecOutcome {
    pub ok: bool,
    pub result: Value,
    pub error: Option<AgentError>,
    /// Waited for output without learning anything new; exempt from loop detection.
    pub silent_wait: bool,
    /// Whether the result may back a completion claim.
    pub evidence_valid: bool,
}

impl ExecOutcome {
    pub fn ok(result: Value) -> Self {
        Self {
            ok: true,
            result,
            error: None,
            silent_wait: false,
            evidence_valid: true,
        }
    }

    pub fn fail(error: AgentError) -> Self {
        Self {
            ok: false,
            result: Value::Null,
            error: Some(error),
            silent_wait: false,
            evidence_valid: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    pub action: ActionRequest,
    pub ok: bool,
    pub result: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentError>,
    pub status: ExecutionStatus,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub silent_wait: bool,
    #[serde(default)]
    pub evidence_valid: bool,
}

impl Observation {
    pub fn executed(action: ActionRequest, outcome: ExecOutcome, elapsed_ms: u64) -> Self {
        Self {
            action,
            ok: outcome.ok,
            result: outcome.result,
            error: outcome.error,
            status: ExecutionStatus::Executed,
            elapsed_ms,
            silent_wait: outcome.silent_wait,
            evidence_valid: outcome.ok && outcome.evidence_valid,
        }
    }

    fn failed(action: ActionRequest, error: AgentError, status: ExecutionStatus) -> Self {
        Self {
            action,
            ok: false,
            result: Value::Null,
            error: Some(error),
            status,
            elapsed_ms: 0,
            silent_wait: false,
            evidence_valid: false,
        }
    }

    pub fn rejected(action: ActionRequest, error: AgentError) -> Self {
        Self::failed(action, error, ExecutionStatus::Rejected)
    }

    pub fn timed_out(action: ActionRequest, code: ErrorCode, elapsed_ms: u64) -> Self {
        let message = match code {
            ErrorCode::BatchTimeout => "action batch exceeded its deadline",
            _ => "action exceeded its deadline",
        };
        Self {
            elapsed_ms,
            ..Self::failed(
                action,
                AgentError::recoverable(code, message),
                ExecutionStatus::TimedOut,
            )
        }
    }

    pub fn interrupted(action: ActionRequest) -> Self {
        Self::failed(
            action,
            AgentError::recoverable(
                ErrorCode::Cancelled,
                "action was interrupted before it finished; its effects are unknown",
            ),
            ExecutionStatus::Interrupted,
        )
    }

    pub fn deferred(action: ActionRequest, reason: &str) -> Self {
        Self {
            action,
            ok: false,
            result: json!({
                "status": "deferred",
                "reason": reason,
                "note": "This action did not run. Call it again if it is still needed.",
            }),
            error: None,
            status: ExecutionStatus::Deferred,
            elapsed_ms: 0,
            silent_wait: false,
            evidence_valid: false,
        }
    }

    /// Tool message paired with the assistant tool call of the same id.
    pub fn tool_message(&self, evidence: &Evidence) -> Message {
        let mut body = json!({
            "ok": self.ok,
            "result": self.result,
            "evidence": {"id": evidence.id, "valid": evidence.valid},
        });
        if let Some(error) = &self.error {
            body["error"] = json!({
                "code": error.code,
                "message": error.message,
                "reason": error.reason,
            });
        }
        if self.status != ExecutionStatus::Executed {
            body["status"] = json!(self.status);
        }
        Message::tool(self.action.id.clone(), body.to_string())
    }
}

/// Reference to one observation that a completion claim may cite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub id: String,
    pub run_id: String,
    pub batch_id: String,
    pub action_id: String,
    pub tool: String,
    pub valid: bool,
}

impl Evidence {
    pub fn from_observation(run_id: &str, batch_id: &str, observation: &Observation) -> Self {
        Self {
            id: format!("evidence:{batch_id}:{}", observation.action.id),
            run_id: run_id.to_string(),
            batch_id: batch_id.to_string(),
            action_id: observation.action.id.clone(),
            tool: observation.action.name.clone(),
            valid: observation.evidence_valid,
        }
    }
}

/// Observations of one batch, in the order of the original actions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObservationBatch {
    pub batch_id: String,
    pub observations: Vec<Observation>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action() -> ActionRequest {
        ActionRequest {
            id: "a1".into(),
            name: "command".into(),
            arguments: json!({"command": "true"}),
            concurrency_key: None,
        }
    }

    #[test]
    fn tool_message_carries_result_evidence_and_status() {
        let observation = Observation::executed(action(), ExecOutcome::ok(json!({"n": 1})), 5);
        let evidence = Evidence::from_observation("r1", "b1", &observation);
        assert_eq!(evidence.id, "evidence:b1:a1");
        assert!(evidence.valid);
        let message = observation.tool_message(&evidence);
        assert_eq!(message.tool_call_id.as_deref(), Some("a1"));
        let body: Value = serde_json::from_str(&message.content).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["result"]["n"], 1);
        assert_eq!(body["evidence"]["id"], "evidence:b1:a1");
        assert!(body.get("status").is_none());

        let deferred = Observation::deferred(action(), "task_steering");
        let evidence = Evidence::from_observation("r1", "b1", &deferred);
        assert!(!evidence.valid);
        let body: Value = serde_json::from_str(&deferred.tool_message(&evidence).content).unwrap();
        assert_eq!(body["status"], "deferred");
        assert_eq!(body["result"]["reason"], "task_steering");
        // The model is told what the status means for it.
        assert!(body["result"]["note"]
            .as_str()
            .unwrap()
            .contains("did not run"));
    }

    #[test]
    fn failed_execution_never_yields_valid_evidence() {
        let mut outcome = ExecOutcome::fail(AgentError::recoverable(ErrorCode::ActionFailed, "x"));
        outcome.evidence_valid = true;
        let observation = Observation::executed(action(), outcome, 1);
        assert!(!observation.evidence_valid);
    }
}
