//! Model access: OpenAI-compatible protocols over streaming HTTP, and the
//! adapters that turn a model response into the runtime's decision.

mod chat;
mod error;
mod http;
mod openai;
mod reasoner;
mod responses;
mod sse;

pub use error::{ErrorKind, ProviderError};
pub use http::{ByteStream, HttpClient, HttpResponse, ReqwestClient};
pub use openai::{OpenAiProvider, Protocol};
pub use reasoner::{
    ProviderReasoner, ProviderSummarizer, ASK_USER_TOOL, COMPLETE_TOOL, SUMMARY_PROMPT_VERSION,
};

use async_trait::async_trait;
use mindcode_core::{Message, ProviderContext, ToolCall, ToolSpec, Usage};

#[derive(Clone, Copy)]
pub struct ModelRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    pub session_id: Option<&'a str>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelResponse {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    /// As reported by the protocol, e.g. `stop`, `tool_calls`, `length`, `completed`.
    pub finish_reason: Option<String>,
    pub usage: Usage,
    /// Original response items needed for stateless continuation with this account and model.
    pub provider_context: Option<ProviderContext>,
}

/// Receives answer text as it streams in.
pub type TextSink<'a> = &'a (dyn Fn(&str) + Send + Sync);

#[async_trait]
pub trait Provider: Send + Sync {
    /// Makes a single attempt. Cancelled by dropping the future.
    async fn complete(
        &self,
        request: ModelRequest<'_>,
        on_text: TextSink<'_>,
    ) -> Result<ModelResponse, ProviderError>;
}
