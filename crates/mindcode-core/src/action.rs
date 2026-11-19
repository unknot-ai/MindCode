use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    ReadOnly,
    Write,
    Dangerous,
}

/// Tool definition as exposed to the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments object.
    pub parameters: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency_key: Option<String>,
}

impl ActionRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("action id must not be empty".into());
        }
        if self.name.trim().is_empty() {
            return Err("action name must not be empty".into());
        }
        if !self.arguments.is_object() {
            return Err("action arguments must be a JSON object".into());
        }
        Ok(())
    }
}

/// Every action runs as part of a batch; each action yields exactly one observation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionBatch {
    pub id: String,
    pub actions: Vec<ActionRequest>,
}

impl ActionBatch {
    pub fn validate(&self) -> Result<(), String> {
        if self.actions.is_empty() {
            return Err("action batch must not be empty".into());
        }
        let mut seen = HashSet::new();
        for action in &self.actions {
            action.validate()?;
            if !seen.insert(action.id.as_str()) {
                return Err(format!("duplicate action id: {}", action.id));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOp {
    Read,
    Write,
    Edit,
}

/// File target resolved while preparing an action, used for authorization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIntent {
    pub operation: FileOp,
    pub raw_path: String,
    pub path: PathBuf,
    pub outside_workspace: bool,
}

/// A tool may replace the default action and batch deadlines. Run and task
/// deadlines still apply in every case.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionTimeout {
    #[default]
    Default,
    After(Duration),
    Unlimited,
}

/// An action after validation and risk assessment, before authorization.
#[derive(Clone, Debug)]
pub struct PreparedAction {
    pub action: ActionRequest,
    pub risk: Risk,
    pub file_intent: Option<FileIntent>,
    /// Ask the user even when the risk alone would not require it.
    pub requires_confirmation: bool,
    /// Tool-declared deadline that replaces the default action timeout.
    pub timeout: ActionTimeout,
}

/// One-time authorization to execute a single action.
///
/// Deliberately neither `Clone` nor `Copy`: executing consumes it. Only the
/// permission controller is expected to call [`ExecutionPermit::issue`].
#[derive(Debug)]
pub struct ExecutionPermit {
    run_id: String,
    action_id: String,
}

impl ExecutionPermit {
    pub fn issue(run_id: impl Into<String>, action_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            action_id: action_id.into(),
        }
    }

    pub fn covers(&self, run_id: &str, action_id: &str) -> bool {
        self.run_id == run_id && self.action_id == action_id
    }
}

/// Identity of the Run on whose behalf an action is prepared or executed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionContext {
    pub session_id: Option<String>,
    pub task_id: Option<String>,
    pub run_id: String,
    pub agent_id: String,
    pub step: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn action(id: &str) -> ActionRequest {
        ActionRequest {
            id: id.into(),
            name: "read".into(),
            arguments: json!({}),
            concurrency_key: None,
        }
    }

    #[test]
    fn batch_validation_rejects_empty_duplicate_and_malformed() {
        let empty = ActionBatch {
            id: "b".into(),
            actions: vec![],
        };
        assert!(empty.validate().is_err());

        let duplicate = ActionBatch {
            id: "b".into(),
            actions: vec![action("a"), action("a")],
        };
        assert!(duplicate.validate().is_err());

        let mut bad = action("a");
        bad.arguments = json!([]);
        let malformed = ActionBatch {
            id: "b".into(),
            actions: vec![bad],
        };
        assert!(malformed.validate().is_err());

        let ok = ActionBatch {
            id: "b".into(),
            actions: vec![action("a"), action("c")],
        };
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn permit_is_bound_to_run_and_action() {
        let permit = ExecutionPermit::issue("r1", "a1");
        assert!(permit.covers("r1", "a1"));
        assert!(!permit.covers("r1", "a2"));
        assert!(!permit.covers("r2", "a1"));
    }
}
