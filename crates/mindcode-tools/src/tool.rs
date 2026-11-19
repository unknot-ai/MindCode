use async_trait::async_trait;
use mindcode_core::{
    ActionContext, ActionTimeout, AgentError, ErrorCode, ExecOutcome, FileIntent, PreparedAction,
    Risk, ToolSpec,
};
use serde_json::Value;

/// What one particular call would do, assessed before it is authorized.
#[derive(Clone, Debug)]
pub struct Plan {
    pub risk: Risk,
    pub file_intent: Option<FileIntent>,
    /// Ask the user in `ask_user` mode even if the risk alone would not.
    pub requires_confirmation: bool,
    /// Replaces the runtime's default action deadline.
    pub timeout: ActionTimeout,
    /// Read-only calls with the same key never run concurrently.
    pub concurrency_key: Option<String>,
}

impl Plan {
    pub fn new(risk: Risk) -> Self {
        Self {
            risk,
            file_intent: None,
            requires_confirmation: false,
            timeout: ActionTimeout::Default,
            concurrency_key: None,
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    /// Assesses a call without side effects. `arguments` already match the
    /// schema; `Err` explains to the model why the call is not acceptable.
    fn plan(&self, ctx: &ActionContext, arguments: &Value) -> Result<Plan, String>;

    /// Runs an authorized call. Cancelled by dropping the future.
    async fn call(&self, ctx: &ActionContext, prepared: &PreparedAction) -> ExecOutcome;
}

/// A failed call the model can react to. `reason` is a stable code.
pub fn failure(reason: &str, message: impl Into<String>) -> ExecOutcome {
    ExecOutcome::fail(AgentError::recoverable(ErrorCode::ActionFailed, message).with_reason(reason))
}
