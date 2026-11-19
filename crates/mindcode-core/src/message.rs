use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Marks messages written by the runtime rather than by the user or the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlKind {
    /// Feedback after a rejected completion claim.
    CompletionRejected,
    /// Instruction to continue a task in a follow-up Run.
    Continuation,
    /// Summary that replaced older history during compaction.
    Summary,
    /// Message delivered from another agent's inbox.
    Inbox,
    /// Changes to the available skills disclosed to this conversation.
    Skills,
    /// Current workspace, permissions and agent identity.
    Environment,
    /// Assistant text retained for a quiet default heartbeat, hidden from clients.
    HeartbeatQuiet,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderContext {
    pub source: String,
    pub model: String,
    pub items: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<ControlKind>,
    /// Opaque response state, replayed only to its originating provider and model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_context: Option<ProviderContext>,
}

impl Message {
    fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            control: None,
            provider_context: None,
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(Role::Assistant, content)
    }

    pub fn with_provider_context(mut self, context: Option<ProviderContext>) -> Self {
        self.provider_context = context;
        self
    }

    pub fn assistant_tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            tool_calls,
            ..Self::new(Role::Assistant, content)
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(tool_call_id.into()),
            ..Self::new(Role::Tool, content)
        }
    }

    pub fn control(kind: ControlKind, content: impl Into<String>) -> Self {
        Self {
            control: Some(kind),
            ..Self::new(Role::User, content)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serde_round_trip_omits_empty_fields() {
        let message = Message::user("hi");
        let value = serde_json::to_value(&message).unwrap();
        assert_eq!(value, json!({"role": "user", "content": "hi"}));
        assert_eq!(serde_json::from_value::<Message>(value).unwrap(), message);

        let call = ToolCall {
            id: "a1".into(),
            name: "read".into(),
            arguments: json!({"path": "x"}),
        };
        let message = Message::assistant_tool_calls("", vec![call]);
        let text = serde_json::to_string(&message).unwrap();
        assert_eq!(serde_json::from_str::<Message>(&text).unwrap(), message);
    }

    #[test]
    fn context_updates_keep_their_control_kind_when_stored() {
        for (kind, name) in [
            (ControlKind::Skills, "skills"),
            (ControlKind::Environment, "environment"),
        ] {
            let message = Message::control(kind, "update");
            let value = serde_json::to_value(&message).unwrap();
            assert_eq!(value["control"], name);
            assert_eq!(serde_json::from_value::<Message>(value).unwrap(), message);
        }
    }
}
