//! What MindCode adds to ACP v1. Extension methods carry a leading
//! underscore on the wire; the ACP SDK strips it, so the names here have none.

use mindcode_core::QuestionOption;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Session-independent provider login and model discovery.
pub const AUTH: &str = "mindcode/auth";

/// A model selection bound to the credentials used to discover its catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginSelection {
    pub provider: String,
    pub model: String,
    pub credential_id: String,
}

/// Notification: a Run of the session's task has started.
pub const RUN: &str = "mindcode/run";
/// Request to the client: the agent asks the user a question.
pub const ASK_USER: &str = "mindcode/ask_user";
/// Request to the agent: input for the task that is running.
pub const STEER: &str = "mindcode/steer";
/// Request to the agent: what the session is doing.
pub const STATUS: &str = "mindcode/status";
/// Stop this session's owner, preserving its saved conversation.
pub const SESSION_STOP: &str = "mindcode/session_stop";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionStop {
    pub session_id: String,
}

/// Inspect or enable/disable this session's heartbeat.
pub const HEARTBEAT: &str = "mindcode/heartbeat";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatStatus {
    pub enabled: bool,
    /// Unix seconds; None while disabled or executing without a new reservation.
    pub next_wake_at: Option<u64>,
    pub reason: String,
    pub running: bool,
    pub failures: u32,
    pub recent: Vec<HeartbeatRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatRecord {
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub outcome: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HeartbeatRequest {
    pub session_id: String,
    pub enabled: Option<bool>,
}
/// Request to the agent: follow an automatically started Run without adding input.
pub const FOLLOW: &str = "mindcode/follow";
/// Request to compact an idle session's context.
pub const COMPACT: &str = "mindcode/compact";
/// Notification about a session's current compaction operation.
pub const COMPACTION: &str = "mindcode/compaction";
/// Notification: a permission request the client was sent needs no answer
/// any more. The request carries its ID in `_meta.mindcode.requestId`.
pub const PERMISSION_CLOSED: &str = "mindcode/permission_closed";

pub fn wire(method: &str) -> String {
    format!("_{method}")
}

/// Whether `_meta.mindcode.interactions` announces the extensions above.
pub fn interactions(meta: Option<&Map<String, Value>>) -> bool {
    meta.and_then(|meta| meta.get("mindcode"))
        .and_then(|mindcode| mindcode.get("interactions"))
        .and_then(Value::as_u64)
        == Some(1)
}

/// Whether the client accepts structured options in `_mindcode/ask_user`.
pub fn question_options(meta: Option<&Map<String, Value>>) -> bool {
    meta.and_then(|meta| meta.get("mindcode"))
        .and_then(|mindcode| mindcode.get("questionOptions"))
        .and_then(Value::as_u64)
        == Some(1)
}

/// The result of `initialize`, the same from the bridge and from an owner.
pub fn initialize_result() -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": {"loadSession": true, "sessionCapabilities": {"list": {}}},
        "agentInfo": {"name": "mindcode", "version": env!("CARGO_PKG_VERSION")},
        "_meta": {"mindcode": {"interactions": 1, "questionOptions": 1}},
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunNotice {
    pub session_id: String,
    pub task_id: String,
    pub run_number: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub automatic: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionClosed {
    pub session_id: String,
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Follow {
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Compact {
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionNotice {
    pub session_id: String,
    #[serde(flatten)]
    pub status: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUser {
    pub session_id: String,
    pub task_id: String,
    pub run_number: u32,
    pub request_id: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<QuestionOption>,
}

/// Either an answer or a refusal to give one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskUserReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Steer {
    pub session_id: String,
    pub task_id: String,
    pub run_number: u32,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerReply {
    pub queued: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub session_id: String,
    pub workspace: String,
    /// `provider/model`.
    pub model: String,
    pub permissions: String,
    pub task: Option<TaskState>,
    /// Connected clients, the one asking included.
    pub clients: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskState {
    pub task_id: String,
    pub status: String,
    pub reason: String,
    pub run_number: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_payloads_use_the_wire_names() {
        let notice = RunNotice {
            session_id: "s".into(),
            task_id: "t".into(),
            run_number: 2,
            automatic: false,
        };
        assert_eq!(
            serde_json::to_value(&notice).unwrap(),
            json!({"sessionId": "s", "taskId": "t", "runNumber": 2})
        );
        assert_eq!(wire(RUN), "_mindcode/run");

        let answer: AskUserReply = serde_json::from_value(json!({"answer": "yes"})).unwrap();
        assert_eq!(answer.answer.as_deref(), Some("yes"));
        let refusal: AskUserReply = serde_json::from_value(json!({"cancelled": true})).unwrap();
        assert!(refusal.cancelled && refusal.answer.is_none());
        assert_eq!(
            serde_json::to_value(AskUserReply::default()).unwrap(),
            json!({})
        );
    }

    #[test]
    fn interactions_need_the_exact_version() {
        let meta = |value: Value| value.as_object().cloned();
        assert!(interactions(
            meta(json!({"mindcode": {"interactions": 1}})).as_ref()
        ));
        assert!(!interactions(
            meta(json!({"mindcode": {"interactions": 2}})).as_ref()
        ));
        assert!(!interactions(None));
        let result = initialize_result();
        assert!(interactions(result["_meta"].as_object()));
    }

    #[test]
    fn question_options_are_an_independent_versioned_capability() {
        let meta = |value: Value| value.as_object().cloned();
        assert!(question_options(
            meta(json!({"mindcode": {"questionOptions": 1}})).as_ref()
        ));
        assert!(!question_options(
            meta(json!({"mindcode": {"interactions": 1}})).as_ref()
        ));
        for version in [json!(2), json!(true), json!("1")] {
            assert!(!question_options(
                meta(json!({"mindcode": {"questionOptions": version}})).as_ref()
            ));
        }
        assert!(!question_options(None));
        assert!(question_options(initialize_result()["_meta"].as_object()));
    }

    #[test]
    fn old_questions_default_to_no_options_and_keep_their_wire_shape() {
        let old = json!({
            "sessionId": "s", "taskId": "t", "runNumber": 1,
            "requestId": "q", "question": "Which colour?",
        });
        let mut question: AskUser = serde_json::from_value(old.clone()).unwrap();
        assert!(question.options.is_empty());
        assert_eq!(serde_json::to_value(&question).unwrap(), old);

        question.options.push(QuestionOption {
            label: "Blue".into(),
            description: String::new(),
        });
        let wire = serde_json::to_value(&question).unwrap();
        assert_eq!(wire["options"], json!([{"label": "Blue"}]));
        assert_eq!(serde_json::from_value::<AskUser>(wire).unwrap(), question);
    }

    #[test]
    fn compaction_requires_a_session_and_flattens_lifecycle_notifications() {
        assert!(serde_json::from_value::<Compact>(json!({})).is_err());
        assert!(
            serde_json::from_value::<Compact>(json!({"sessionId":"s", "prompt":"extra"})).is_err()
        );
        let request: Compact = serde_json::from_value(json!({"sessionId":"s"})).unwrap();
        assert_eq!(request.session_id, "s");
        let status = json!({"id":"compact-1", "trigger":"manual", "state":"finished", "beforeTokens":1000, "afterTokens":100, "estimated":true});
        let notice = CompactionNotice {
            session_id: "s".into(),
            status: status.clone(),
        };
        let wire = serde_json::to_value(&notice).unwrap();
        assert_eq!(wire["sessionId"], "s");
        assert_eq!(wire["state"], "finished");
        assert_eq!(
            serde_json::from_value::<CompactionNotice>(wire).unwrap(),
            notice
        );
    }
}
