use crate::chat::{self, ChatDecoder};
use crate::responses::{self, ResponsesDecoder};
use crate::sse::SseParser;
use crate::{HttpClient, ModelRequest, ModelResponse, Provider, ProviderError, TextSink};
use async_trait::async_trait;
use futures::StreamExt;
use mindcode_auth::Credential;
use std::sync::Arc;

/// Error bodies are only read for their message.
const ERROR_BODY_LIMIT: usize = 64 * 1024;
pub(crate) const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// `POST {base_url}/chat/completions`
    Chat,
    /// `POST {base_url}/responses`
    Responses,
}

impl Protocol {
    /// Protocol names as written in `models.json`.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "openai-chat" => Some(Self::Chat),
            "openai-responses" => Some(Self::Responses),
            _ => None,
        }
    }
}

enum Decoder {
    Chat(ChatDecoder),
    Responses(ResponsesDecoder),
}

impl Decoder {
    fn is_done(&self) -> bool {
        match self {
            Self::Chat(decoder) => decoder.is_done(),
            Self::Responses(decoder) => decoder.is_done(),
        }
    }
}

pub struct OpenAiProvider {
    protocol: Protocol,
    base_url: String,
    credential: Option<Credential>,
    /// Headers that carry the session id, for services that route by it.
    session_headers: Vec<String>,
    /// Body field that carries the session id, such as `prompt_cache_key`.
    session_field: Option<String>,
    client: Arc<dyn HttpClient>,
}

impl OpenAiProvider {
    pub fn new(
        protocol: Protocol,
        base_url: impl Into<String>,
        api_key: Option<String>,
        client: Arc<dyn HttpClient>,
    ) -> Self {
        Self {
            protocol,
            base_url: base_url.into(),
            credential: api_key.map(Credential::ApiKey),
            session_headers: Vec::new(),
            session_field: None,
            client,
        }
    }

    /// Binds requests to a saved account, resolving its current token each time.
    pub fn with_credential(mut self, credential: Credential) -> Self {
        self.credential = Some(credential);
        self
    }

    /// Sends the session id of a request in these headers and this body field.
    pub fn with_session_id_in(mut self, headers: Vec<String>, field: Option<String>) -> Self {
        self.session_headers = headers;
        self.session_field = field;
        self
    }

    fn url(&self) -> String {
        let path = match self.protocol {
            Protocol::Chat => "chat/completions",
            Protocol::Responses => "responses",
        };
        format!("{}/{path}", self.base_url.trim_end_matches('/'))
    }

    fn chatgpt_source(&self) -> Result<Option<String>, ProviderError> {
        let Some(credential @ Credential::ChatGpt { .. }) = &self.credential else {
            if self.base_url.trim_end_matches('/') == CODEX_BASE_URL {
                return Err(ProviderError::protocol(
                    "The Codex endpoint requires ChatGPT sign-in; API keys use the OpenAI API endpoint",
                ));
            }
            return Ok(None);
        };
        if self.protocol != Protocol::Responses
            || self.base_url.trim_end_matches('/') != CODEX_BASE_URL
        {
            return Err(ProviderError::protocol(
                "ChatGPT sign-in requires Responses at https://chatgpt.com/backend-api/codex",
            ));
        }
        Ok(Some(credential.identity()))
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    async fn complete(
        &self,
        request: ModelRequest<'_>,
        on_text: TextSink<'_>,
    ) -> Result<ModelResponse, ProviderError> {
        let source = self.chatgpt_source()?;
        let mut body = match (&source, self.protocol) {
            (Some(source), _) => responses::encode_chatgpt_request(&request, source),
            (None, Protocol::Chat) => chat::encode_request(&request),
            (None, Protocol::Responses) => responses::encode_request(&request),
        };
        let mut headers = vec![("accept".to_string(), "text/event-stream".to_string())];
        if let Some(credential) = &self.credential {
            let key = match credential {
                Credential::ApiKey(key) => key.clone(),
                Credential::ChatGpt { .. } => {
                    let auth = mindcode_auth::resolve_authorization(credential)
                        .await
                        .map_err(ProviderError::authentication)?;
                    if let Some(account_id) = auth.account_id {
                        headers.push(("chatgpt-account-id".into(), account_id));
                    }
                    headers.push(("originator".into(), "mindcode".into()));
                    headers.push(("user-agent".into(), mindcode_auth::CLIENT_USER_AGENT.into()));
                    auth.access_token
                }
            };
            headers.push(("authorization".to_string(), format!("Bearer {key}")));
        }
        if let Some(session_id) = request.session_id {
            if source.is_some() {
                headers.push(("session-id".to_string(), session_id.to_string()));
                body["prompt_cache_key"] = session_id.into();
            } else {
                for name in &self.session_headers {
                    headers.push((name.clone(), session_id.to_string()));
                }
                if let Some(field) = &self.session_field {
                    body[field.as_str()] = session_id.into();
                }
            }
        }

        let mut response = self
            .client
            .post(&self.url(), &headers, &body)
            .await
            .map_err(ProviderError::transport)?;
        if !(200..300).contains(&response.status) {
            let mut text = Vec::new();
            while let Some(Ok(chunk)) = response.body.next().await {
                text.extend_from_slice(&chunk);
                if text.len() >= ERROR_BODY_LIMIT {
                    break;
                }
            }
            let mut error = ProviderError::from_response(
                response.status,
                &response.headers,
                &String::from_utf8_lossy(&text),
            );
            if source.is_some() && response.status == 401 {
                error
                    .message
                    .push_str(". Sign in to ChatGPT again with /login.");
            }
            return Err(error);
        }

        let mut parser = SseParser::default();
        let mut decoder = match (source, self.protocol) {
            (Some(source), _) => Decoder::Responses(ResponsesDecoder::with_context(
                source,
                request.model.to_string(),
            )),
            (None, Protocol::Chat) => Decoder::Chat(ChatDecoder::default()),
            (None, Protocol::Responses) => Decoder::Responses(ResponsesDecoder::default()),
        };
        // Some services keep the connection open after the last event.
        while !decoder.is_done() {
            let Some(chunk) = response.body.next().await else {
                break;
            };
            let chunk = chunk.map_err(ProviderError::transport)?;
            for data in parser.feed(&chunk) {
                match &mut decoder {
                    Decoder::Chat(decoder) => decoder.push(&data, on_text)?,
                    Decoder::Responses(decoder) => decoder.push(&data, on_text)?,
                }
            }
        }
        match decoder {
            Decoder::Chat(decoder) => decoder.finish(),
            Decoder::Responses(decoder) => decoder.finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ErrorKind, HttpResponse};
    use mindcode_core::{Message, Summarizer, SummaryStrategy, ToolSpec};
    use serde_json::json;
    use serde_json::Value;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct AuthFixture(PathBuf);

    impl AuthFixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "mindcode-provider-auth-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let fixture = Self(dir);
            fixture.token("first-token");
            fixture
        }

        fn token(&self, token: &str) {
            let expires = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3600;
            std::fs::write(
                self.0.join("auth-openai-codex.json"),
                json!({
                    "login_generation":0,
                    "profiles":{"p1":{
                        "subject":"fixture-user", "account_id":"fixture-workspace", "email":null,
                        "id_token":null,
                        "access_token":token, "refresh_token":"fixture-refresh",
                        "expires_at":expires
                    }}
                })
                .to_string(),
            )
            .unwrap();
        }

        fn credential(&self) -> Credential {
            Credential::ChatGpt {
                directory: self.0.clone(),
                profile_id: "p1".into(),
            }
        }
    }

    impl Drop for AuthFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// URL, headers and body of one request.
    type Seen = (String, Vec<(String, String)>, Value);

    struct Canned {
        status: u16,
        chunks: Vec<&'static str>,
        seen: Mutex<Vec<Seen>>,
    }

    impl Canned {
        fn new(status: u16, chunks: &[&'static str]) -> Arc<Self> {
            Arc::new(Self {
                status,
                chunks: chunks.to_vec(),
                seen: Mutex::default(),
            })
        }
    }

    #[async_trait]
    impl HttpClient for Canned {
        async fn post(
            &self,
            url: &str,
            headers: &[(String, String)],
            body: &Value,
        ) -> Result<HttpResponse, String> {
            self.seen
                .lock()
                .unwrap()
                .push((url.to_string(), headers.to_vec(), body.clone()));
            let chunks: Vec<Result<Vec<u8>, String>> = self
                .chunks
                .iter()
                .map(|chunk| Ok(chunk.as_bytes().to_vec()))
                .collect();
            Ok(HttpResponse {
                status: self.status,
                headers: vec![("Retry-After".into(), "3".into())],
                body: Box::pin(futures::stream::iter(chunks)),
            })
        }
    }

    fn request(messages: &[Message]) -> ModelRequest<'_> {
        ModelRequest {
            model: "m1",
            messages,
            tools: &[],
            session_id: Some("s1"),
        }
    }

    const SUMMARY_STREAM: &[&str] = &[
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Summary.\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
    ];

    #[tokio::test]
    async fn chatgpt_resolves_current_credentials_for_each_request_and_protects_required_fields() {
        let fixture = AuthFixture::new();
        let client = Canned::new(200, SUMMARY_STREAM);
        let provider =
            OpenAiProvider::new(Protocol::Responses, CODEX_BASE_URL, None, client.clone())
                .with_credential(fixture.credential())
                .with_session_id_in(
                    vec![
                        "authorization".into(),
                        "chatgpt-account-id".into(),
                        "originator".into(),
                    ],
                    Some("store".into()),
                );
        let messages = [Message::system("system prompt"), Message::user("hello")];
        provider
            .complete(request(&messages), &|_| {})
            .await
            .unwrap();
        fixture.token("rotated-token");
        provider
            .complete(request(&messages), &|_| {})
            .await
            .unwrap();
        let seen = client.seen.lock().unwrap();
        for (index, token) in ["first-token", "rotated-token"].iter().enumerate() {
            let (url, headers, body) = &seen[index];
            assert_eq!(url, "https://chatgpt.com/backend-api/codex/responses");
            assert_eq!(
                headers
                    .iter()
                    .filter(|(name, _)| name == "authorization")
                    .count(),
                1
            );
            assert!(headers.contains(&("authorization".into(), format!("Bearer {token}"))));
            assert!(headers.contains(&("chatgpt-account-id".into(), "fixture-workspace".into())));
            assert!(headers.contains(&("originator".into(), "mindcode".into())));
            assert!(
                headers.contains(&("user-agent".into(), mindcode_auth::CLIENT_USER_AGENT.into()))
            );
            assert!(headers.contains(&("session-id".into(), "s1".into())));
            assert_eq!(body["prompt_cache_key"], "s1");
            assert_eq!(body["store"], false);
            assert_eq!(body["instructions"], "system prompt");
        }
    }

    #[tokio::test]
    async fn chatgpt_replays_stateless_tool_turns_with_the_same_profile() {
        let fixture = AuthFixture::new();
        let items = json!([
            {"type":"reasoning","id":"rs1","summary":[],"encrypted_content":"encrypted state"},
            {"type":"function_call","id":"fc1","call_id":"call1","name":"read","arguments":"{\"path\":\"a\"}"}
        ]);
        let client = Canned::new(
            200,
            &[
                r#"data: {"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc1","call_id":"call1","name":"read","arguments":"{\"path\":\"a\"}"}}

data: {"type":"response.completed","response":{"output":[{"type":"reasoning","id":"rs1","summary":[],"encrypted_content":"encrypted state"},{"type":"function_call","id":"fc1","call_id":"call1","name":"read","arguments":"{\"path\":\"a\"}"}]}}

"#,
            ],
        );
        let provider =
            OpenAiProvider::new(Protocol::Responses, CODEX_BASE_URL, None, client.clone())
                .with_credential(fixture.credential());
        let mut messages = vec![Message::system("instructions"), Message::user("read a")];
        let tools = [ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type":"object","properties":{"path":{"type":"string"}}}),
        }];
        let response = provider
            .complete(
                ModelRequest {
                    tools: &tools,
                    ..request(&messages)
                },
                &|_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            response.provider_context.as_ref().unwrap().source,
            "chatgpt-codex:p1"
        );
        messages.push(
            Message::assistant_tool_calls(response.content, response.tool_calls)
                .with_provider_context(response.provider_context),
        );
        messages.push(Message::tool("call1", "contents"));
        provider
            .complete(
                ModelRequest {
                    tools: &tools,
                    ..request(&messages)
                },
                &|_| {},
            )
            .await
            .unwrap();
        let seen = client.seen.lock().unwrap();
        assert_eq!(seen[0].2["tools"][0]["type"], "function");
        assert_eq!(seen[0].2["tools"][0]["strict"], false);
        assert_eq!(
            &seen[1].2["input"].as_array().unwrap()[1..3],
            items.as_array().unwrap()
        );
        assert_eq!(seen[1].2["input"][3]["call_id"], "call1");
        assert_eq!(seen[1].2["input"][3]["type"], "function_call_output");
    }

    #[tokio::test]
    async fn chatgpt_rejected_credentials_require_login_without_falling_back() {
        let fixture = AuthFixture::new();
        let client = Canned::new(401, &[r#"{"error":{"message":"expired access token"}}"#]);
        let provider =
            OpenAiProvider::new(Protocol::Responses, CODEX_BASE_URL, None, client.clone())
                .with_credential(fixture.credential());
        let error = provider.complete(request(&[]), &|_| {}).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Authentication);
        assert!(!error.retryable);
        assert!(error.message.contains("/login"));
        assert_eq!(client.seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn chatgpt_never_sends_credentials_to_custom_endpoints_or_chat_completions() {
        let client = Canned::new(200, SUMMARY_STREAM);
        for (protocol, url) in [
            (Protocol::Responses, "https://elsewhere.example/v1"),
            (Protocol::Responses, "http://chatgpt.com/backend-api/codex"),
            (Protocol::Responses, "https://api.openai.com/v1"),
            (
                Protocol::Responses,
                "https://chatgpt.com/backend-api/codex/other",
            ),
            (Protocol::Chat, CODEX_BASE_URL),
        ] {
            let provider = OpenAiProvider::new(protocol, url, None, client.clone())
                .with_credential(Credential::ChatGpt {
                    directory: PathBuf::from("/does-not-exist"),
                    profile_id: "p1".into(),
                });
            let error = provider.complete(request(&[]), &|_| {}).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Protocol);
        }
        for key in [None, Some("fixture-api-key".into())] {
            let provider =
                OpenAiProvider::new(Protocol::Responses, CODEX_BASE_URL, key, client.clone());
            let error = provider.complete(request(&[]), &|_| {}).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Protocol);
        }
        assert!(client.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn both_compaction_strategies_use_the_subscription_transport_without_output_caps() {
        let fixture = AuthFixture::new();
        let client = Canned::new(200, SUMMARY_STREAM);
        let provider = Arc::new(
            OpenAiProvider::new(Protocol::Responses, CODEX_BASE_URL, None, client.clone())
                .with_credential(fixture.credential()),
        );
        let tools = vec![ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type":"object"}),
        }];
        let summarizer = crate::ProviderSummarizer::new(provider, "m1").with_tools(tools);
        let history = [
            Message::system("original instructions"),
            Message::user("work"),
            Message::assistant("result"),
        ];
        for strategy in [SummaryStrategy::InContext, SummaryStrategy::Standalone] {
            assert_eq!(
                summarizer
                    .summarize(&history, 4096, strategy)
                    .await
                    .unwrap()
                    .content
                    .unwrap(),
                "Summary."
            );
        }
        let seen = client.seen.lock().unwrap();
        let primary = &seen[0].2;
        assert_eq!(primary["instructions"], "original instructions");
        assert_eq!(primary["tools"][0]["type"], "function");
        assert!(
            primary["input"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("at most 4096 tokens")
        );
        let fallback = &seen[1].2;
        assert!(fallback["instructions"]
            .as_str()
            .unwrap()
            .contains("at most 4096 tokens"));
        assert!(fallback.get("tools").is_none());
        assert!(!fallback["input"]
            .to_string()
            .contains("original instructions"));
        for (_, _, body) in seen.iter() {
            assert_eq!(body["store"], false);
            assert_eq!(body["stream"], true);
            for field in ["max_output_tokens", "max_completion_tokens", "max_tokens"] {
                assert!(body.get(field).is_none());
            }
        }
    }

    #[tokio::test]
    async fn chat_streams_text_and_sends_credentials() {
        let client = Canned::new(
            200,
            &[
                "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\ndata: {\"choi",
                "ces\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ],
        );
        let provider = OpenAiProvider::new(
            Protocol::Chat,
            "https://example.test/v1/",
            Some("secret".into()),
            client.clone(),
        )
        .with_session_id_in(
            vec!["x-session-id".into(), "x-session-affinity".into()],
            Some("prompt_cache_key".into()),
        );
        let messages = [Message::user("hi")];
        let streamed = Mutex::new(String::new());
        let response = provider
            .complete(request(&messages), &|delta| {
                streamed.lock().unwrap().push_str(delta)
            })
            .await
            .unwrap();

        assert_eq!(response.content, "Hello");
        assert_eq!(*streamed.lock().unwrap(), "Hello");
        let seen = client.seen.lock().unwrap();
        let (url, headers, body) = &seen[0];
        assert_eq!(url, "https://example.test/v1/chat/completions");
        assert!(headers.contains(&("authorization".into(), "Bearer secret".into())));
        assert!(headers.contains(&("x-session-id".into(), "s1".into())));
        assert!(headers.contains(&("x-session-affinity".into(), "s1".into())));
        assert_eq!(body["prompt_cache_key"], "s1");
        assert_eq!(body["model"], "m1");
    }

    #[tokio::test]
    async fn responses_protocol_uses_its_own_endpoint_and_decoder() {
        let client = Canned::new(
            200,
            &[
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{}}\n\n",
            ],
        );
        let provider = OpenAiProvider::new(
            Protocol::Responses,
            "https://example.test/v1",
            None,
            client.clone(),
        );
        let messages = [Message::user("hi")];
        let response = provider
            .complete(request(&messages), &|_| {})
            .await
            .unwrap();

        assert_eq!(response.content, "ok");
        let seen = client.seen.lock().unwrap();
        assert_eq!(seen[0].0, "https://example.test/v1/responses");
        assert!(seen[0].1.iter().all(|(name, _)| name != "authorization"));
        // The session id goes nowhere unless headers or a field are named.
        assert!(seen[0].1.iter().all(|(_, value)| value != "s1"));
        assert!(!seen[0].2.to_string().contains("s1"));
        assert!(seen[0].2.get("input").is_some());
    }

    #[tokio::test]
    async fn http_errors_are_classified() {
        let client = Canned::new(429, &["{\"error\":{\"message\":\"slow down\"}}"]);
        let provider = OpenAiProvider::new(Protocol::Chat, "https://example.test", None, client);
        let messages = [Message::user("hi")];
        let error = provider
            .complete(request(&messages), &|_| {})
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::RateLimited);
        assert_eq!(error.status, Some(429));
        assert_eq!(error.message, "slow down");
        assert_eq!(error.retry_after, Some(std::time::Duration::from_secs(3)));
    }

    #[test]
    fn protocol_names() {
        assert_eq!(Protocol::parse("openai-chat"), Some(Protocol::Chat));
        assert_eq!(
            Protocol::parse("openai-responses"),
            Some(Protocol::Responses)
        );
        assert_eq!(Protocol::parse("anthropic"), None);
    }
}
