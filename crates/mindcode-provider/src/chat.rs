//! OpenAI Chat Completions: request encoding and stream decoding.

use crate::{ModelRequest, ModelResponse, ProviderError, TextSink};
use mindcode_core::{Message, Role, ToolCall, Usage};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

pub(crate) fn encode_message(message: &Message) -> Value {
    let role = role_name(message.role);
    if let Some(call_id) = &message.tool_call_id {
        return json!({"role": role, "tool_call_id": call_id, "content": message.content});
    }
    if message.tool_calls.is_empty() {
        return json!({"role": role, "content": message.content});
    }
    let calls: Vec<Value> = message
        .tool_calls
        .iter()
        .map(|call| {
            json!({
                "id": call.id,
                "type": "function",
                "function": {"name": call.name, "arguments": call.arguments.to_string()},
            })
        })
        .collect();
    let content = if message.content.is_empty() {
        Value::Null
    } else {
        json!(message.content)
    };
    json!({"role": role, "content": content, "tool_calls": calls})
}

pub(crate) fn encode_request(request: &ModelRequest<'_>) -> Value {
    let messages: Vec<Value> = request.messages.iter().map(encode_message).collect();
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    },
                })
            })
            .collect();
        body["tools"] = json!(tools);
        body["parallel_tool_calls"] = json!(true);
    }
    body
}

/// Parses the accumulated arguments of one tool call.
pub(crate) fn parse_arguments(name: &str, raw: &str) -> Result<Value, ProviderError> {
    let raw = if raw.trim().is_empty() { "{}" } else { raw };
    match serde_json::from_str::<Value>(raw) {
        Ok(value) if value.is_object() => Ok(value),
        _ => Err(ProviderError::protocol(format!(
            "tool call {name} carries arguments that are not a JSON object"
        ))),
    }
}

#[derive(Default)]
pub(crate) struct PartialCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

pub(crate) fn finish_calls(
    calls: BTreeMap<u64, PartialCall>,
    truncated: bool,
) -> Result<Vec<ToolCall>, ProviderError> {
    calls
        .into_values()
        .map(|call| {
            // Cut-off arguments are reported through the finish reason instead.
            let arguments = match parse_arguments(&call.name, &call.arguments) {
                Err(_) if truncated => json!({}),
                other => other?,
            };
            Ok(ToolCall {
                id: call.id,
                name: call.name,
                arguments,
            })
        })
        .collect()
}

fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

#[derive(Default)]
pub(crate) struct ChatDecoder {
    content: String,
    calls: BTreeMap<u64, PartialCall>,
    finish_reason: Option<String>,
    usage: Usage,
    done: bool,
}

impl ChatDecoder {
    pub fn push(&mut self, data: &str, on_text: TextSink<'_>) -> Result<(), ProviderError> {
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let chunk: Value = serde_json::from_str(data)
            .map_err(|_| ProviderError::protocol("stream carried data that is not JSON"))?;
        if let Some(error) = chunk.get("error").filter(|e| !e.is_null()) {
            return Err(ProviderError::in_stream(error));
        }
        let usage = &chunk["usage"];
        if usage.is_object() {
            self.usage = Usage {
                input_tokens: count(&usage["prompt_tokens"]),
                output_tokens: count(&usage["completion_tokens"]),
                cached_input_tokens: count(&usage["prompt_tokens_details"]["cached_tokens"]),
            };
        }
        let choice = &chunk["choices"][0];
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish_reason = Some(reason.to_string());
        }
        let delta = &choice["delta"];
        if let Some(text) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            self.content.push_str(text);
            on_text(text);
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let index = call["index"].as_u64().unwrap_or(0);
            let partial = self.calls.entry(index).or_default();
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                partial.id = id.to_string();
            }
            let function = &call["function"];
            if let Some(name) = function["name"].as_str() {
                partial.name.push_str(name);
            }
            if let Some(arguments) = function["arguments"].as_str() {
                partial.arguments.push_str(arguments);
            }
        }
        Ok(())
    }

    /// Nothing more of this response will arrive.
    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn finish(self) -> Result<ModelResponse, ProviderError> {
        if !self.done && self.finish_reason.is_none() {
            return Err(ProviderError::transport(
                "stream ended before the response was complete",
            ));
        }
        let truncated = self.finish_reason.as_deref() == Some("length");
        Ok(ModelResponse {
            content: self.content,
            tool_calls: finish_calls(self.calls, truncated)?,
            finish_reason: self.finish_reason,
            usage: self.usage,
            provider_context: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorKind;
    use mindcode_core::ToolSpec;
    use std::sync::Mutex;

    #[test]
    fn encodes_messages_and_tools() {
        let call = ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: json!({"path": "a"}),
        };
        let messages = [
            Message::system("sys"),
            Message::user("hi"),
            Message::assistant_tool_calls("", vec![call]),
            Message::tool("c1", "{\"ok\":true}"),
        ];
        let tools = [ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object"}),
        }];
        let body = encode_request(&ModelRequest {
            model: "m",
            messages: &messages,
            tools: &tools,
            session_id: None,
        });
        assert_eq!(body["model"], "m");
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["messages"][0],
            json!({"role": "system", "content": "sys"})
        );
        let assistant = &body["messages"][2];
        assert!(assistant["content"].is_null());
        assert_eq!(
            assistant["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"a\"}"
        );
        assert_eq!(
            body["messages"][3],
            json!({"role": "tool", "tool_call_id": "c1", "content": "{\"ok\":true}"})
        );
        assert_eq!(body["tools"][0]["function"]["name"], "read");
        assert_eq!(body["parallel_tool_calls"], true);

        let bare = encode_request(&ModelRequest {
            model: "m",
            messages: &messages[..1],
            tools: &[],
            session_id: None,
        });
        assert!(bare.get("tools").is_none() && bare.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn requests_omit_output_limits() {
        let body = encode_request(&ModelRequest {
            model: "m",
            messages: &[],
            tools: &[],
            session_id: None,
        });
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("max_tokens").is_none());
    }

    fn decode(events: &[&str]) -> (Result<ModelResponse, ProviderError>, String) {
        let text = Mutex::new(String::new());
        let sink = |delta: &str| text.lock().unwrap().push_str(delta);
        let mut decoder = ChatDecoder::default();
        let mut result = Ok(());
        for event in events {
            result = decoder.push(event, &sink);
            if result.is_err() {
                break;
            }
        }
        let response = result.and_then(|()| decoder.finish());
        (response, text.into_inner().unwrap())
    }

    #[test]
    fn decodes_text_and_usage() {
        let (response, streamed) = decode(&[
            r#"{"choices":[{"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
            r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":8}}}"#,
            "[DONE]",
        ]);
        let response = response.unwrap();
        assert_eq!(response.content, "Hello");
        assert_eq!(streamed, "Hello");
        assert_eq!(response.finish_reason.as_deref(), Some("stop"));
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 12,
                output_tokens: 3,
                cached_input_tokens: 8
            }
        );
    }

    #[test]
    fn assembles_parallel_tool_calls_from_deltas() {
        let (response, _) = decode(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"pa"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","function":{"name":"command","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let calls = response.unwrap().tool_calls;
        assert_eq!(calls.len(), 2);
        assert_eq!(
            (calls[0].id.as_str(), calls[0].name.as_str()),
            ("c1", "read")
        );
        assert_eq!(calls[0].arguments, json!({"path": "a"}));
        assert_eq!(calls[1].arguments, json!({}));
    }

    #[test]
    fn reports_broken_streams() {
        let (cut, _) = decode(&[r#"{"choices":[{"delta":{"content":"Hel"}}]}"#]);
        let cut = cut.unwrap_err();
        assert_eq!(cut.kind, ErrorKind::Transport);
        assert!(cut.retryable);

        let (bad, _) = decode(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"[1]"}}]},"finish_reason":"tool_calls"}]}"#,
        ]);
        assert_eq!(bad.unwrap_err().kind, ErrorKind::Protocol);

        let (truncated, _) = decode(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"pa"}}]},"finish_reason":"length"}]}"#,
        ]);
        assert_eq!(truncated.unwrap().finish_reason.as_deref(), Some("length"));

        let (upstream, _) = decode(&[r#"{"error":{"message":"overloaded"}}"#]);
        let upstream = upstream.unwrap_err();
        assert_eq!(upstream.kind, ErrorKind::Upstream);
        assert_eq!(upstream.message, "overloaded");
    }
}
