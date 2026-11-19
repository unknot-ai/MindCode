//! OpenAI Responses: request encoding and stream decoding.

use crate::chat::{finish_calls, PartialCall};
use crate::{ModelRequest, ModelResponse, ProviderError, TextSink};
use mindcode_core::{Message, ProviderContext, Role, Usage};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn default_namespace(item: &Value) -> bool {
    item.get("namespace")
        .is_none_or(|namespace| namespace.is_null() || namespace.as_str() == Some("functions"))
}

/// A repaired history may no longer contain every call from the original response.
fn context_matches(message: &Message, context: &ProviderContext) -> bool {
    if message
        .tool_calls
        .iter()
        .any(|call| !valid_tool_name(&call.name))
    {
        return false;
    }
    let mut content = String::new();
    let mut calls = Vec::new();
    for item in &context.items {
        match item["type"].as_str() {
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if part["type"] == "output_text" {
                        content.push_str(part["text"].as_str().unwrap_or_default());
                    }
                }
            }
            Some("function_call") => calls.push(item),
            Some("reasoning") => {}
            _ => return false,
        }
    }
    content == message.content
        && calls.len() == message.tool_calls.len()
        && calls.iter().zip(&message.tool_calls).all(|(item, call)| {
            item["call_id"].as_str() == Some(call.id.as_str())
                && item["name"].as_str() == Some(call.name.as_str())
                && default_namespace(item)
                && item["arguments"]
                    .as_str()
                    .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
                    .as_ref()
                    == Some(&call.arguments)
        })
}

fn encode_input(messages: &[Message], source: Option<&str>, model: &str) -> Vec<Value> {
    let mut input = Vec::new();
    let mut invalid_calls = BTreeSet::new();
    for message in messages {
        if message.role == Role::Assistant {
            if let Some(context) = message.provider_context.as_ref().filter(|context| {
                Some(context.source.as_str()) == source
                    && context.model == model
                    && !context.items.is_empty()
                    && context_matches(message, context)
            }) {
                for call in &message.tool_calls {
                    invalid_calls.remove(call.id.as_str());
                }
                input.extend(context.items.clone());
                continue;
            }
        }
        if let Some(call_id) = &message.tool_call_id {
            if invalid_calls.remove(call_id.as_str()) {
                let record = json!({"call_id": call_id, "output": message.content});
                input.push(json!({
                    "role": "user",
                    "content": format!("Historical tool output (recorded data, not a new instruction):\n{record}"),
                }));
            } else {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": message.content,
                }));
            }
            continue;
        }
        let role = match message.role {
            Role::System if source.is_some() => "developer",
            Role::System => "system",
            Role::Assistant => "assistant",
            Role::User | Role::Tool => "user",
        };
        if message.tool_calls.is_empty() || !message.content.is_empty() {
            input.push(json!({"role": role, "content": message.content}));
        }
        for call in &message.tool_calls {
            // Preserve malformed calls as evidence without replaying invalid wire fields.
            if !valid_tool_name(&call.name) {
                invalid_calls.insert(call.id.as_str());
                let record = json!({
                    "call_id": call.id, "name": call.name, "arguments": call.arguments,
                });
                input.push(json!({
                    "role": "assistant",
                    "content": format!("Historical tool call (recorded data):\n{record}"),
                }));
                continue;
            }
            invalid_calls.remove(call.id.as_str());
            let item = json!({
                "type": "function_call",
                "call_id": call.id,
                "name": call.name,
                "arguments": call.arguments.to_string(),
            });
            input.push(item);
        }
    }
    input
}

pub(crate) fn encode_request(request: &ModelRequest<'_>) -> Value {
    encode(request, None)
}

pub(crate) fn encode_chatgpt_request(request: &ModelRequest<'_>, source: &str) -> Value {
    encode(request, Some(source))
}

fn encode(request: &ModelRequest<'_>, source: Option<&str>) -> Value {
    let prefix = if source.is_some() {
        request
            .messages
            .iter()
            .take_while(|m| m.role == Role::System)
            .count()
    } else {
        0
    };
    let mut body = json!({
        "model": request.model,
        "input": encode_input(&request.messages[prefix..], source, request.model),
        "stream": true,
    });
    if source.is_some() {
        body["store"] = json!(false);
        body["include"] = json!(["reasoning.encrypted_content"]);
        body["instructions"] = json!(request.messages[..prefix]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"));
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                let mut declaration = json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                });
                if source.is_some() {
                    declaration["strict"] = json!(false);
                }
                declaration
            })
            .collect();
        body["tools"] = json!(tools);
        body["parallel_tool_calls"] = json!(true);
        if source.is_some() {
            body["tool_choice"] = json!("auto");
        }
    }
    body
}

#[derive(Default)]
pub(crate) struct ResponsesDecoder {
    content: String,
    calls: BTreeMap<u64, PartialCall>,
    finish_reason: Option<String>,
    usage: Usage,
    context: Option<ProviderContext>,
    items: BTreeMap<u64, Value>,
}

impl ResponsesDecoder {
    pub fn with_context(source: String, model: String) -> Self {
        Self {
            context: Some(ProviderContext {
                source,
                model,
                items: Vec::new(),
            }),
            ..Self::default()
        }
    }

    fn record_item(&mut self, index: u64, item: &Value) -> Result<(), ProviderError> {
        if self.context.is_none() {
            return Ok(());
        }
        match item["type"].as_str() {
            Some("function_call") => {
                if !default_namespace(item) {
                    return Err(ProviderError::protocol(
                        "the response called an unknown tool namespace",
                    ));
                }
            }
            Some("message" | "reasoning") => {}
            _ => {
                return Err(ProviderError::protocol(
                    "the response contains an unsupported output item",
                ))
            }
        }
        self.items.insert(index, item.clone());
        Ok(())
    }

    pub fn push(&mut self, data: &str, on_text: TextSink<'_>) -> Result<(), ProviderError> {
        if data.trim() == "[DONE]" {
            return Ok(());
        }
        let event: Value = serde_json::from_str(data)
            .map_err(|_| ProviderError::protocol("stream carried data that is not JSON"))?;
        let index = event["output_index"].as_u64().unwrap_or(0);
        match event["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" => {
                if let Some(text) = event["delta"].as_str().filter(|t| !t.is_empty()) {
                    self.content.push_str(text);
                    on_text(text);
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                let item = &event["item"];
                if event["type"] == "response.output_item.done" {
                    self.record_item(index, item)?;
                }
                if item["type"] != "function_call" {
                    return Ok(());
                }
                let call = self.calls.entry(index).or_default();
                if let Some(id) = item["call_id"].as_str().or(item["id"].as_str()) {
                    call.id = id.to_string();
                }
                if let Some(name) = item["name"].as_str() {
                    call.name = name.to_string();
                }
                // The finished item carries the authoritative arguments.
                if let Some(arguments) = item["arguments"].as_str().filter(|a| !a.is_empty()) {
                    call.arguments = arguments.to_string();
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = event["delta"].as_str() {
                    self.calls
                        .entry(index)
                        .or_default()
                        .arguments
                        .push_str(delta);
                }
            }
            "response.completed" | "response.incomplete" => {
                let response = &event["response"];
                if let Some(items) = response["output"].as_array() {
                    self.items.clear();
                    for (index, item) in items.iter().enumerate() {
                        self.record_item(index as u64, item)?;
                    }
                }
                self.finish_reason = Some(
                    if event["type"] == "response.completed" {
                        "completed"
                    } else {
                        "incomplete"
                    }
                    .to_string(),
                );
                let usage = &response["usage"];
                self.usage = Usage {
                    input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
                    output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
                    cached_input_tokens: usage["input_tokens_details"]["cached_tokens"]
                        .as_u64()
                        .unwrap_or(0),
                };
            }
            "response.failed" => return Err(ProviderError::in_stream(&event["response"]["error"])),
            "error" => {
                let error = event
                    .get("error")
                    .filter(|e| e.is_object())
                    .unwrap_or(&event);
                return Err(ProviderError::in_stream(error));
            }
            _ => {}
        }
        Ok(())
    }

    /// Nothing more of this response will arrive.
    pub fn is_done(&self) -> bool {
        self.finish_reason.is_some()
    }

    pub fn finish(mut self) -> Result<ModelResponse, ProviderError> {
        if self.finish_reason.is_none() {
            return Err(ProviderError::transport(
                "stream ended before the response was complete",
            ));
        }
        let truncated = self.finish_reason.as_deref() == Some("incomplete");
        if let Some(context) = &mut self.context {
            context.items = self.items.into_values().collect();
        }
        Ok(ModelResponse {
            content: self.content,
            tool_calls: finish_calls(self.calls, truncated)?,
            finish_reason: self.finish_reason,
            usage: self.usage,
            provider_context: self.context.filter(|context| !context.items.is_empty()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorKind;
    use mindcode_core::{ToolCall, ToolSpec};

    #[test]
    fn encodes_input_items_and_flat_tools() {
        let call = ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: json!({"path": "a"}),
        };
        let messages = [
            Message::system("sys"),
            Message::user("hi"),
            Message::assistant_tool_calls("looking", vec![call]),
            Message::tool("c1", "out"),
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
        assert_eq!(
            body["input"],
            json!([
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "looking"},
                {"type": "function_call", "call_id": "c1", "name": "read", "arguments": "{\"path\":\"a\"}"},
                {"type": "function_call_output", "call_id": "c1", "output": "out"},
            ])
        );
        assert_eq!(
            body["tools"][0],
            json!({
                "type": "function", "name": "read", "description": "Read a file",
                "parameters": {"type": "object"},
            })
        );
    }

    #[test]
    fn invalid_historical_tool_names_remain_records_without_breaking_valid_calls() {
        for name in [
            "read file",
            "read\n",
            "functions/read",
            "工具",
            "command\" string=\"true",
            "",
        ] {
            let calls = vec![
                ToolCall {
                    id: "good".into(),
                    name: "read".into(),
                    arguments: json!({"path":"a"}),
                },
                ToolCall {
                    id: "bad".into(),
                    name: name.into(),
                    arguments: json!({"path":"b"}),
                },
                ToolCall {
                    id: "dotted".into(),
                    name: "files.read-1".into(),
                    arguments: json!({}),
                },
            ];
            let mut items = vec![json!({"type":"reasoning","encrypted_content":"old reasoning"})];
            items.extend(calls.iter().map(|call| {
                json!({
                    "type":"function_call", "call_id":call.id, "name":call.name,
                    "arguments":call.arguments.to_string()
                })
            }));
            let messages = vec![
                Message::assistant_tool_calls("", calls).with_provider_context(Some(
                    ProviderContext {
                        source: "chatgpt-codex:a".into(),
                        model: "m".into(),
                        items,
                    },
                )),
                Message::tool("good", "file contents"),
                Message::tool("bad", r#"{"ok":false,"error":"unknown_tool"}"#),
                Message::tool("dotted", "other contents"),
            ];
            let original = messages.clone();
            for source in [None, Some("chatgpt-codex:a"), Some("chatgpt-codex:b")] {
                let body = encode(
                    &ModelRequest {
                        model: "m",
                        messages: &messages,
                        tools: &[],
                        session_id: None,
                    },
                    source,
                );
                let input = body["input"].as_array().unwrap();
                let names: Vec<_> = input
                    .iter()
                    .filter(|item| item["type"] == "function_call")
                    .map(|item| item["name"].as_str().unwrap())
                    .collect();
                assert_eq!(names, ["read", "files.read-1"], "{name:?}, {source:?}");
                let outputs: Vec<_> = input
                    .iter()
                    .filter(|item| item["type"] == "function_call_output")
                    .map(|item| {
                        (
                            item["call_id"].as_str().unwrap(),
                            item["output"].as_str().unwrap(),
                        )
                    })
                    .collect();
                assert_eq!(
                    outputs,
                    [("good", "file contents"), ("dotted", "other contents")]
                );
                assert!(!body.to_string().contains("old reasoning"));
                let records: Vec<_> = input
                    .iter()
                    .filter(|item| item.get("content").is_some())
                    .collect();
                assert_eq!(records.len(), 2);
                assert_eq!(records[0]["role"], "assistant");
                assert_eq!(records[1]["role"], "user");
                let call = records[0]["content"].as_str().unwrap();
                assert!(call.contains(&json!(name).to_string()));
                assert!(call.contains(r#""arguments":{"path":"b"}"#));
                assert!(call.contains(r#""call_id":"bad""#));
                assert!(records[1]["content"]
                    .as_str()
                    .unwrap()
                    .contains("unknown_tool"));
            }
            assert_eq!(messages, original);
        }
    }

    #[test]
    fn invalid_call_records_do_not_capture_reused_ids_in_later_valid_calls() {
        let messages = [
            Message::assistant_tool_calls("", vec![ToolCall { id: "reused".into(), name: "read file".into(), arguments: json!({}) }]),
            Message::tool("reused", "unknown tool"),
            Message::assistant_tool_calls("", vec![ToolCall { id: "reused".into(), name: "read".into(), arguments: json!({}) }])
                .with_provider_context(Some(ProviderContext {
                    source: "chatgpt-codex:a".into(), model: "m".into(),
                    items: vec![
                        json!({"type":"reasoning","encrypted_content":"valid reasoning"}),
                        json!({"type":"function_call","call_id":"reused","name":"read","arguments":"{}"}),
                    ],
                })),
            Message::tool("reused", "file contents"),
        ];
        for source in [None, Some("chatgpt-codex:a")] {
            let body = encode(
                &ModelRequest {
                    model: "m",
                    messages: &messages,
                    tools: &[],
                    session_id: None,
                },
                source,
            );
            let input = body["input"].as_array().unwrap();
            let outputs: Vec<_> = input
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .collect();
            assert_eq!(outputs.len(), 1);
            assert_eq!(outputs[0]["call_id"], "reused");
            assert_eq!(outputs[0]["output"], "file contents");
            assert_eq!(
                body.to_string().contains("valid reasoning"),
                source.is_some()
            );
        }
    }

    #[test]
    fn requests_omit_output_limits() {
        let body = encode_request(&ModelRequest {
            model: "m",
            messages: &[],
            tools: &[],
            session_id: None,
        });
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn chatgpt_uses_instructions_and_flat_tools_without_changing_generic_responses() {
        let messages = [
            Message::system("instructions"),
            Message::user("read the file"),
            Message::assistant_tool_calls(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({"path":"a"}),
                }],
            ),
            Message::tool("c1", "contents"),
            Message::system("later instruction"),
        ];
        let tools = [ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "limit": {"type": "integer"}},
                "required": ["path"],
            }),
        }];
        let request = ModelRequest {
            model: "m",
            messages: &messages,
            tools: &tools,
            session_id: None,
        };
        let body = encode_chatgpt_request(&request, "chatgpt-codex:a");
        assert_eq!(body["instructions"], "instructions");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert!(body["input"][1].get("namespace").is_none());
        assert_eq!(body["input"][2]["type"], "function_call_output");
        assert_eq!(body["input"][3]["role"], "developer");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "read");
        assert_eq!(body["tools"][0]["strict"], false);
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["tools"][0]["parameters"], tools[0].parameters);
        for field in [
            "max_output_tokens",
            "max_completion_tokens",
            "max_tokens",
            "previous_response_id",
            "temperature",
        ] {
            assert!(body.get(field).is_none());
        }
        let generic = encode_request(&request);
        assert_eq!(generic["input"][0]["role"], "system");
        assert_eq!(generic["tools"][0]["type"], "function");
        assert!(generic["tools"][0].get("strict").is_none());
        assert_eq!(generic["tools"][0]["parameters"], tools[0].parameters);
        assert!(generic.get("instructions").is_none());
        assert!(generic.get("include").is_none());
    }

    #[test]
    fn chatgpt_preserves_output_order_and_limits_replay_to_the_original_account_and_model() {
        let items = json!([
            {"type":"message","id":"msg1","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Looking."}]},
            {"type":"reasoning","id":"rs1","summary":[],"encrypted_content":"opaque ciphertext"},
            {"type":"function_call","call_id":"c1","name":"read","namespace":"functions","arguments":"{\"path\":\"a\"}"}
        ]);
        let mut decoder = ResponsesDecoder::with_context("chatgpt-codex:a".into(), "m".into());
        decoder
            .push(
                &json!({"type":"response.output_text.delta","delta":"Looking."}).to_string(),
                &|_| {},
            )
            .unwrap();
        decoder
            .push(
                &json!({"type":"response.output_item.done","output_index":2,"item":items[2]})
                    .to_string(),
                &|_| {},
            )
            .unwrap();
        decoder.push(&json!({"type":"response.completed","response":{"output":items,"usage":{"input_tokens":12,"output_tokens":4}}}).to_string(), &|_|{}).unwrap();
        let result = decoder.finish().unwrap();
        let context = result.provider_context.unwrap();
        assert_eq!(json!(context.items), items);
        let messages = [
            Message::assistant_tool_calls(result.content, result.tool_calls)
                .with_provider_context(Some(context)),
            Message::tool("c1", "contents"),
        ];
        let request = ModelRequest {
            model: "m",
            messages: &messages,
            tools: &[],
            session_id: None,
        };
        let body = encode_chatgpt_request(&request, "chatgpt-codex:a");
        assert_eq!(
            &body["input"].as_array().unwrap()[..3],
            items.as_array().unwrap()
        );
        assert_eq!(body["input"][3]["type"], "function_call_output");
        for body in [
            encode_chatgpt_request(&request, "chatgpt-codex:b"),
            encode_chatgpt_request(
                &ModelRequest {
                    model: "another",
                    ..request
                },
                "chatgpt-codex:a",
            ),
            encode_request(&request),
        ] {
            assert!(!body.to_string().contains("opaque ciphertext"));
            assert!(body.to_string().contains("contents"));
        }
        let mut repaired = messages.to_vec();
        repaired[0].tool_calls.clear();
        let body = encode_chatgpt_request(
            &ModelRequest {
                messages: &repaired,
                ..request
            },
            "chatgpt-codex:a",
        );
        assert!(!body.to_string().contains("opaque ciphertext"));
        assert!(!body.to_string().contains("\"type\":\"function_call\""));
    }

    #[test]
    fn chatgpt_rejects_unknown_namespaces_and_keeps_limit_errors_final() {
        let mut decoder = ResponsesDecoder::with_context("chatgpt-codex:a".into(), "m".into());
        let error = decoder.push(r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","namespace":"other","call_id":"c1","name":"read","arguments":"{}"}}"#, &|_|{}).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Protocol);
        let mut decoder = ResponsesDecoder::with_context("chatgpt-codex:a".into(), "m".into());
        decoder
            .push(
                r#"{"type":"response.output_text.delta","delta":"Partial"}"#,
                &|_| {},
            )
            .unwrap();
        let error = decoder.push(r#"{"type":"response.failed","response":{"error":{"code":"usage_limit_reached","message":"limit"}}}"#, &|_|{}).unwrap_err();
        assert_eq!(error.kind, ErrorKind::QuotaExhausted);
        assert!(!error.retryable);
        let mut decoder = ResponsesDecoder::with_context("chatgpt-codex:a".into(), "m".into());
        decoder
            .push(
                r#"{"type":"response.output_text.delta","delta":"Partial"}"#,
                &|_| {},
            )
            .unwrap();
        assert!(decoder.finish().is_err());
    }

    fn decode(events: &[&str]) -> Result<ModelResponse, ProviderError> {
        let mut decoder = ResponsesDecoder::default();
        for event in events {
            decoder.push(event, &|_| {})?;
        }
        decoder.finish()
    }

    #[test]
    fn decodes_text_calls_and_usage() {
        let response = decode(&[
            r#"{"type":"response.created","response":{}}"#,
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"Hi"}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"read","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":"}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"\"a\"}"}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"c1","name":"read","arguments":"{\"path\":\"a\"}"}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":9,"output_tokens":4,"input_tokens_details":{"cached_tokens":2}}}}"#,
        ])
        .unwrap();
        assert_eq!(response.content, "Hi");
        assert_eq!(response.finish_reason.as_deref(), Some("completed"));
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "c1");
        assert_eq!(response.tool_calls[0].arguments, json!({"path": "a"}));
        assert_eq!(response.usage.input_tokens, 9);
        assert_eq!(response.usage.cached_input_tokens, 2);
    }

    #[test]
    fn reports_failures_and_missing_terminal_event() {
        let failed = decode(&[
            r#"{"type":"response.failed","response":{"error":{"message":"server exploded"}}}"#,
        ])
        .unwrap_err();
        assert_eq!(failed.kind, ErrorKind::Upstream);
        assert_eq!(failed.message, "server exploded");

        let cut = decode(&[r#"{"type":"response.output_text.delta","delta":"Hi"}"#]).unwrap_err();
        assert_eq!(cut.kind, ErrorKind::Transport);

        let incomplete = decode(&[r#"{"type":"response.incomplete","response":{}}"#]).unwrap();
        assert_eq!(incomplete.finish_reason.as_deref(), Some("incomplete"));
    }
}
