use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    ActionRejected,
    ActionUnsupported,
    ActionFailed,
    ActionTimeout,
    BatchTimeout,
    ActionCancelled,
    InvalidDecision,
    ProviderTimeout,
    ProviderError,
    ContextLengthExceeded,
    StepTimeout,
    RunTimeout,
    Cancelled,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentError {
    pub code: ErrorCode,
    pub message: String,
    /// Whether the model can react to this error and keep going.
    #[serde(default)]
    pub recoverable: bool,
    /// Stable machine-readable cause, e.g. `user_denied`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AgentError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            recoverable: false,
            reason: None,
        }
    }

    pub fn recoverable(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            recoverable: true,
            ..Self::new(code, message)
        }
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for AgentError {}
