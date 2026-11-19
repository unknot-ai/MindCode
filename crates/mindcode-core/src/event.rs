use crate::{
    ActionRequest, AgentError, AgentState, Evidence, Message, Observation, QuestionOption, Risk,
    Usage,
};
use serde::{Deserialize, Serialize};

/// Read-only record of something that happened inside a Run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentEvent {
    /// Position within the Run, starting at 1.
    pub seq: u64,
    pub run_id: String,
    pub timestamp_ms: u64,
    /// Run state at the time of emission.
    pub state: AgentState,
    #[serde(flatten)]
    pub kind: EventKind,
}

// Events are created, handed to the sink and dropped; boxing the large ones buys nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    StateChanged {
        from: AgentState,
        to: AgentState,
    },
    BudgetSnapshot {
        max_steps: u32,
        max_tool_calls: Option<u32>,
        total_timeout_ms: Option<u64>,
    },
    ReasoningStarted {
        step: u32,
    },
    TextDelta {
        delta: String,
    },
    InboxDelivered {
        message_ids: Vec<String>,
    },
    DecisionCreated {
        step: u32,
        decision: String,
        batch_id: Option<String>,
        actions: Vec<ActionRequest>,
        usage: Usage,
    },
    ActionValidated {
        action_id: String,
        allowed: bool,
        risk: Option<Risk>,
        reason: Option<String>,
    },
    ActionStarted {
        action_id: String,
        name: String,
        risk: Risk,
    },
    ActionFinished {
        action_id: String,
        ok: bool,
        elapsed_ms: u64,
    },
    ObservationCreated {
        batch_id: String,
        observation: Observation,
        evidence: Evidence,
    },
    /// The Run appended a message to the model context. Emitted exactly once
    /// per committed message, in context order.
    MessageAppended {
        message: Message,
    },
    UserInputRequested {
        prompt_id: String,
        question: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<QuestionOption>,
    },
    UserInputReceived {
        prompt_id: String,
    },
    CompletionAccepted {
        summary: String,
    },
    CompletionRejected {
        reasons: Vec<String>,
    },
    FinalCreated {
        final_answer: String,
    },
    ErrorCreated {
        error: AgentError,
    },
}

impl EventKind {
    pub fn name(&self) -> &'static str {
        match self {
            EventKind::StateChanged { .. } => "state_changed",
            EventKind::BudgetSnapshot { .. } => "budget_snapshot",
            EventKind::ReasoningStarted { .. } => "reasoning_started",
            EventKind::TextDelta { .. } => "text_delta",
            EventKind::InboxDelivered { .. } => "inbox_delivered",
            EventKind::DecisionCreated { .. } => "decision_created",
            EventKind::ActionValidated { .. } => "action_validated",
            EventKind::ActionStarted { .. } => "action_started",
            EventKind::ActionFinished { .. } => "action_finished",
            EventKind::ObservationCreated { .. } => "observation_created",
            EventKind::MessageAppended { .. } => "message_appended",
            EventKind::UserInputRequested { .. } => "user_input_requested",
            EventKind::UserInputReceived { .. } => "user_input_received",
            EventKind::CompletionAccepted { .. } => "completion_accepted",
            EventKind::CompletionRejected { .. } => "completion_rejected",
            EventKind::FinalCreated { .. } => "final_created",
            EventKind::ErrorCreated { .. } => "error_created",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_serializes_flat_with_type_tag() {
        let event = AgentEvent {
            seq: 3,
            run_id: "r1".into(),
            timestamp_ms: 10,
            state: AgentState::Thinking,
            kind: EventKind::TextDelta { delta: "hi".into() },
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["type"], "text_delta");
        assert_eq!(value["delta"], "hi");
        assert_eq!(value["state"], "thinking");
        assert_eq!(event.kind.name(), value["type"]);
        assert_eq!(serde_json::from_value::<AgentEvent>(value).unwrap(), event);
    }

    #[test]
    fn questions_in_old_traces_default_to_no_options() {
        let old = serde_json::json!({
            "seq": 3, "run_id": "r1", "timestamp_ms": 10,
            "state": "waiting_for_user", "type": "user_input_requested",
            "prompt_id": "p1", "question": "Which file?"
        });
        let mut event: AgentEvent = serde_json::from_value(old.clone()).unwrap();
        let EventKind::UserInputRequested { options, .. } = &mut event.kind else {
            panic!("expected a question");
        };
        assert!(options.is_empty());
        options.push(QuestionOption {
            label: "a.txt".into(),
            description: "Only the current file".into(),
        });
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["options"][0]["label"], "a.txt");
        assert_eq!(serde_json::from_value::<AgentEvent>(wire).unwrap(), event);
        let legacy: AgentEvent = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(serde_json::to_value(legacy).unwrap(), old);
    }
}
