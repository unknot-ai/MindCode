use crate::{ModelRequest, ModelResponse, Provider, ProviderError, TextSink};
use async_trait::async_trait;
use mindcode_core::question::{
    MAX_OPTION_DESCRIPTION_BYTES, MAX_OPTION_LABEL_BYTES, MAX_QUESTION_OPTIONS,
};
use mindcode_core::{
    estimate_message_tokens, new_id, validate_question, AcceptanceCriterion, ActionBatch,
    ActionRequest, AgentDecision, AgentError, CompletionClaim, ControlKind, Decision, ErrorCode,
    Message, QuestionOption, ReasonRequest, Reasoner, Role, Summarizer, SummaryResult,
    SummaryStrategy, ToolCall, ToolSpec,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Control decisions are offered to the model as tools next to the real ones.
pub const ASK_USER_TOOL: &str = "ask_user";
pub const COMPLETE_TOOL: &str = "complete";
pub const COMPLETE_SILENTLY_TOOL: &str = "complete_silently";

const MAX_RETRIES: u32 = 5;

/// Finish reasons that mean the response is not a usable decision.
const UNFINISHED: [&str; 8] = [
    "length",
    "content_filter",
    "incomplete",
    "failed",
    "cancelled",
    "canceled",
    "queued",
    "in_progress",
];

pub const SUMMARY_PROMPT_VERSION: &str = "5";
const SUMMARY_PROMPT: &str = include_str!("../prompts/compact.md");
const STANDALONE_SUMMARY_PROMPT: &str = include_str!("../prompts/compact-standalone.md");

fn backoff(attempt: u32) -> Duration {
    let ceiling = f64::min(30.0, 2f64.powi(attempt.saturating_sub(1).min(5) as i32));
    Duration::from_secs_f64(ceiling / 2.0 * (1.0 + fastrand::f64()))
}

/// Repeats a request while the failure is transient and nothing has been
/// shown yet. A successful but empty response is retried once.
async fn complete_with_retry(
    provider: &dyn Provider,
    request: ModelRequest<'_>,
    on_text: TextSink<'_>,
    retry_empty: bool,
) -> Result<ModelResponse, ProviderError> {
    let emitted = AtomicBool::new(false);
    let forward = |delta: &str| {
        emitted.store(true, Ordering::Relaxed);
        on_text(delta);
    };
    let mut empty_retried = false;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let delay = match provider.complete(request, &forward).await {
            Ok(response) => {
                let empty = response.content.trim().is_empty()
                    && response.tool_calls.is_empty()
                    && matches!(
                        response.finish_reason.as_deref(),
                        Some("stop" | "completed")
                    );
                if !empty || !retry_empty || empty_retried {
                    return Ok(response);
                }
                empty_retried = true;
                backoff(attempt)
            }
            Err(error) => {
                let give_up =
                    !error.retryable || emitted.load(Ordering::Relaxed) || attempt > MAX_RETRIES;
                if give_up {
                    return Err(error);
                }
                // A server hint is a lower bound for the wait.
                backoff(attempt).max(error.retry_after.unwrap_or_default())
            }
        };
        tokio::time::sleep(delay).await;
    }
}

fn invalid(message: impl Into<String>) -> AgentError {
    AgentError::new(ErrorCode::InvalidDecision, message)
}

fn control_tools(criteria: &[AcceptanceCriterion]) -> Vec<ToolSpec> {
    let mut tools = vec![ToolSpec {
        name: ASK_USER_TOOL.into(),
        description: "Ask the user for information required to continue the current task. \
            Offer concise options when useful; the user can also answer freely."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "question": {"type": "string"},
                "options": {
                    "type": "array",
                    "maxItems": MAX_QUESTION_OPTIONS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "label": {
                                "type": "string", "minLength": 1,
                                "maxLength": MAX_OPTION_LABEL_BYTES,
                                "description": "A nonempty label, at most 256 UTF-8 bytes."
                            },
                            "description": {
                                "type": "string", "maxLength": MAX_OPTION_DESCRIPTION_BYTES,
                                "description": "Optional detail, at most 2048 UTF-8 bytes."
                            }
                        },
                        "required": ["label"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["question"],
            "additionalProperties": false,
        }),
    }];
    // Without criteria a plain text answer completes the task.
    if !criteria.is_empty() {
        tools.push(ToolSpec {
            name: COMPLETE_TOOL.into(),
            description: format!(
                "Propose task completion with evidence for each acceptance criterion. \
                 Acceptance criteria: {}",
                json!(criteria)
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "summary": {"type": "string"},
                    "final_answer": {"type": "string"},
                    "criterion_evidence": {
                        "type": "object",
                        "description": "Keys are the exact acceptance criterion IDs of this \
                            task. Values are the exact evidence id strings found in tool \
                            results, not descriptions of results.",
                        "additionalProperties": {"type": "array", "items": {"type": "string"}},
                    },
                },
                "required": ["summary", "criterion_evidence"],
                "additionalProperties": false,
            }),
        });
    }
    tools
}

fn control_decision(call: ToolCall) -> Result<Decision, AgentError> {
    let text = |key: &str| call.arguments[key].as_str().map(str::to_string);
    if call.name == COMPLETE_SILENTLY_TOOL {
        let summary = text("summary")
            .filter(|summary| !summary.trim().is_empty())
            .ok_or_else(|| invalid("complete_silently requires a nonempty summary"))?;
        return Ok(Decision::CompleteSilently { summary });
    }
    if call.name == ASK_USER_TOOL {
        let question = text("question")
            .filter(|q| !q.trim().is_empty())
            .ok_or_else(|| invalid("ask_user requires a question"))?;
        let options: Vec<QuestionOption> = match call.arguments.get("options") {
            None => Vec::new(),
            Some(value) => serde_json::from_value(value.clone()).map_err(|_| {
                invalid("ask_user options must contain labels and optional descriptions")
            })?,
        };
        validate_question(&question, &options).map_err(invalid)?;
        return Ok(Decision::AskUser { question, options });
    }
    let summary = text("summary").ok_or_else(|| invalid("complete requires a summary"))?;
    let mut criterion_evidence = BTreeMap::new();
    match &call.arguments["criterion_evidence"] {
        Value::Null => {}
        Value::Object(map) => {
            for (criterion, references) in map {
                let references: Option<Vec<String>> = match references {
                    Value::String(one) => Some(vec![one.clone()]),
                    Value::Array(many) => many
                        .iter()
                        .map(|item| item.as_str().map(str::to_string))
                        .collect(),
                    _ => None,
                };
                let references = references
                    .ok_or_else(|| invalid("criterion_evidence values must be evidence ids"))?;
                criterion_evidence.insert(criterion.clone(), references);
            }
        }
        _ => return Err(invalid("criterion_evidence must be an object")),
    }
    Ok(Decision::Complete {
        final_answer: text("final_answer").unwrap_or_else(|| summary.clone()),
        claim: CompletionClaim {
            summary,
            criterion_evidence,
        },
    })
}

fn to_decision(response: ModelResponse) -> Result<AgentDecision, AgentError> {
    let unfinished = response
        .finish_reason
        .as_deref()
        .filter(|reason| UNFINISHED.contains(reason));
    if let Some(reason) = unfinished {
        return Err(
            invalid(format!("the model response did not finish: {reason}")).with_reason(reason),
        );
    }
    let ModelResponse {
        content,
        mut tool_calls,
        mut provider_context,
        usage,
        ..
    } = response;
    if tool_calls.is_empty() {
        if content.trim().is_empty() {
            return Err(invalid("the model returned neither text nor tool calls"));
        }
        return Ok(AgentDecision {
            usage,
            provider_context,
            ..AgentDecision::complete(content)
        });
    }
    let is_control = |call: &ToolCall| {
        matches!(
            call.name.as_str(),
            ASK_USER_TOOL | COMPLETE_TOOL | COMPLETE_SILENTLY_TOOL
        )
    };
    let decision = if tool_calls.iter().any(is_control) {
        if tool_calls.len() != 1 {
            return Err(invalid(
                "a control decision cannot be mixed with other tool calls",
            ));
        }
        // These calls become host control flow, not paired function outputs.
        provider_context = None;
        control_decision(tool_calls.remove(0))?
    } else {
        let actions = tool_calls
            .into_iter()
            .map(|call| ActionRequest {
                id: if call.id.is_empty() {
                    new_id("call")
                } else {
                    call.id
                },
                name: call.name,
                arguments: call.arguments,
                concurrency_key: None,
            })
            .collect();
        Decision::Actions {
            batch: ActionBatch {
                id: new_id("batch"),
                actions,
            },
        }
    };
    Ok(AgentDecision {
        decision,
        assistant_content: content,
        provider_context,
        usage,
    })
}

/// Asks a model for the next decision.
pub struct ProviderReasoner {
    provider: Arc<dyn Provider>,
    model: String,
    tools: Vec<ToolSpec>,
    session_id: Option<String>,
}

impl ProviderReasoner {
    /// `tools` are the tools the executor can run; their names must not
    /// collide with the control tools.
    pub fn new(
        provider: Arc<dyn Provider>,
        model: impl Into<String>,
        tools: Vec<ToolSpec>,
    ) -> Result<Self, String> {
        if let Some(tool) = tools.iter().find(|tool| {
            matches!(
                tool.name.as_str(),
                ASK_USER_TOOL | COMPLETE_TOOL | COMPLETE_SILENTLY_TOOL
            )
        }) {
            return Err(format!("tool name {} is reserved", tool.name));
        }
        Ok(Self {
            provider,
            model: model.into(),
            tools,
            session_id: None,
        })
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Everything offered to the model for a task with these criteria.
    pub fn request_tools(&self, criteria: &[AcceptanceCriterion]) -> Vec<ToolSpec> {
        let mut tools = self.tools.clone();
        tools.extend(control_tools(criteria));
        tools
    }
}

fn silent_completion_tool() -> ToolSpec {
    ToolSpec {
        name: COMPLETE_SILENTLY_TOOL.into(),
        description: "Finish this default heartbeat without a user-facing reply only when \
            there is no meaningful progress, new result, anomaly or pending user decision to \
            report. Provide a nonempty summary for the retained execution record. If there \
            is anything worth reporting, reply normally instead. This does not disable \
            heartbeat or change its schedule."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "string", "minLength": 1,
                    "description": "Record what was checked and why no user-facing reply is needed."
                }
            },
            "required": ["summary"],
            "additionalProperties": false
        }),
    }
}

#[async_trait]
impl Reasoner for ProviderReasoner {
    fn estimate_tokens(&self, messages: &[Message], criteria: &[AcceptanceCriterion]) -> u64 {
        let mut tools = self.request_tools(criteria);
        // Estimation has no task permission flag; include the optional control
        // tool conservatively without offering it to ordinary requests.
        if criteria.is_empty() {
            tools.push(silent_completion_tool());
        }
        let tool_tokens = serde_json::to_vec(&tools).map_or(0, |json| json.len() as u64 / 4);
        estimate_message_tokens(messages) + tool_tokens + 8 * tools.len() as u64
    }

    async fn decide(&self, request: ReasonRequest<'_>) -> Result<AgentDecision, AgentError> {
        let allow_silent_completion =
            request.allow_silent_completion && request.criteria.is_empty();
        let mut tools = self.request_tools(request.criteria);
        if allow_silent_completion {
            tools.push(silent_completion_tool());
        }
        let model_request = ModelRequest {
            model: &self.model,
            messages: request.messages,
            tools: &tools,
            session_id: self.session_id.as_deref(),
        };
        let response =
            complete_with_retry(self.provider.as_ref(), model_request, request.on_text, true)
                .await?;
        let decision = to_decision(response)?;
        if matches!(decision.decision, Decision::CompleteSilently { .. })
            && !allow_silent_completion
        {
            return Err(invalid("complete_silently is not available for this task"));
        }
        Ok(decision)
    }
}

/// Condenses history with the same model that does the work.
pub struct ProviderSummarizer {
    provider: Arc<dyn Provider>,
    model: String,
    tools: Vec<ToolSpec>,
    session_id: Option<String>,
}

impl ProviderSummarizer {
    pub fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
            tools: Vec::new(),
            session_id: None,
        }
    }

    /// The tools of the decision requests. An in-context summary request
    /// repeats them so that it shares the prefix those requests have cached.
    pub fn with_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }
}

fn summary_messages(
    history: &[Message],
    max_output_tokens: u64,
    strategy: SummaryStrategy,
) -> Vec<Message> {
    let budget = format!(
        "Output budget: at most {max_output_tokens} tokens, including any reasoning tokens. Finish the summary within this budget."
    );
    match strategy {
        SummaryStrategy::InContext => {
            let mut messages = history.to_vec();
            messages.push(Message::user(format!("{SUMMARY_PROMPT}\n{budget}")));
            messages
        }
        SummaryStrategy::Standalone => {
            let conversation: Vec<_> = history
                .iter()
                .filter(|message| {
                    message.role != Role::System
                        && !matches!(
                            message.control,
                            Some(ControlKind::Skills | ControlKind::Environment)
                        )
                })
                .cloned()
                .map(|mut message| {
                    message.provider_context = None;
                    message
                })
                .collect();
            vec![
                Message::system(format!("{STANDALONE_SUMMARY_PROMPT}\n{budget}")),
                Message::user(json!({ "conversation": conversation }).to_string()),
            ]
        }
    }
}

#[async_trait]
impl Summarizer for ProviderSummarizer {
    async fn summarize(
        &self,
        messages: &[Message],
        max_output_tokens: u64,
        strategy: SummaryStrategy,
    ) -> Result<SummaryResult, AgentError> {
        if max_output_tokens == 0 {
            return Err(invalid("the summary output budget must be positive"));
        }
        let messages = summary_messages(messages, max_output_tokens, strategy);
        // A standalone request shares no prefix with the decision requests.
        let tools: &[ToolSpec] = match strategy {
            SummaryStrategy::InContext => &self.tools,
            SummaryStrategy::Standalone => &[],
        };
        let request = ModelRequest {
            model: &self.model,
            messages: &messages,
            tools,
            session_id: self.session_id.as_deref(),
        };
        // Preserve invalid responses and their usage instead of retrying them away.
        let response = complete_with_retry(self.provider.as_ref(), request, &|_| {}, false).await?;
        let content = if !response.tool_calls.is_empty() {
            Err(invalid("the compaction response contains tool calls")
                .with_reason("summary_tool_calls"))
        } else if !matches!(
            response.finish_reason.as_deref(),
            Some("stop" | "completed")
        ) {
            Err(invalid("the compaction response did not finish normally")
                .with_reason("summary_incomplete"))
        } else if response.content.trim().is_empty() {
            Err(invalid("the model returned an empty summary").with_reason("summary_empty"))
        } else if response.usage.output_tokens > max_output_tokens {
            Err(invalid("the compaction response exceeds its output budget")
                .with_reason("summary_output_limit"))
        } else {
            Ok(response.content)
        };
        Ok(SummaryResult {
            content,
            usage: response.usage,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorKind;
    use mindcode_core::{ControlKind, Role, Usage};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use tokio::time::Instant;

    type Scripted = Result<ModelResponse, ProviderError>;

    /// Replays scripted attempts; `say` is streamed before each of them.
    #[derive(Default)]
    struct Fake {
        script: Mutex<VecDeque<Scripted>>,
        say: Option<&'static str>,
        calls: Mutex<Vec<(Vec<String>, Vec<Message>)>>,
        session_ids: Mutex<Vec<Option<String>>>,
    }

    impl Fake {
        fn new(script: Vec<Scripted>) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(script.into()),
                ..Self::default()
            })
        }

        fn attempts(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl Provider for Fake {
        async fn complete(&self, request: ModelRequest<'_>, on_text: TextSink<'_>) -> Scripted {
            let tools = request.tools.iter().map(|t| t.name.clone()).collect();
            self.calls
                .lock()
                .unwrap()
                .push((tools, request.messages.to_vec()));
            self.session_ids
                .lock()
                .unwrap()
                .push(request.session_id.map(str::to_owned));
            if let Some(text) = self.say {
                on_text(text);
            }
            self.script
                .lock()
                .unwrap()
                .pop_front()
                .expect("script exhausted")
        }
    }

    fn text(content: &str) -> Scripted {
        Ok(ModelResponse {
            content: content.into(),
            finish_reason: Some("stop".into()),
            usage: Usage {
                input_tokens: 5,
                output_tokens: 1,
                cached_input_tokens: 0,
            },
            ..ModelResponse::default()
        })
    }

    fn calls(content: &str, calls: &[(&str, &str, Value)]) -> Scripted {
        Ok(ModelResponse {
            content: content.into(),
            tool_calls: calls
                .iter()
                .map(|(id, name, arguments)| ToolCall {
                    id: id.to_string(),
                    name: name.to_string(),
                    arguments: arguments.clone(),
                })
                .collect(),
            finish_reason: Some("tool_calls".into()),
            usage: Usage::default(),
            provider_context: None,
        })
    }

    fn failure(retryable: bool, retry_after: Option<u64>) -> Scripted {
        Err(ProviderError {
            kind: ErrorKind::Upstream,
            status: Some(503),
            message: "busy".into(),
            retryable,
            retry_after: retry_after.map(Duration::from_secs),
        })
    }

    fn read_tool() -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn decide_with(
        fake: &Arc<Fake>,
        criteria: &[AcceptanceCriterion],
    ) -> Result<AgentDecision, AgentError> {
        decide_with_permission(fake, criteria, false).await
    }

    async fn decide_with_permission(
        fake: &Arc<Fake>,
        criteria: &[AcceptanceCriterion],
        allow_silent_completion: bool,
    ) -> Result<AgentDecision, AgentError> {
        let reasoner = ProviderReasoner::new(fake.clone(), "m", vec![read_tool()]).unwrap();
        let messages = [Message::user("hi")];
        reasoner
            .decide(ReasonRequest {
                run_id: "r1",
                step: 1,
                messages: &messages,
                criteria,
                allow_silent_completion,
                on_text: &|_| {},
            })
            .await
    }

    async fn decide(fake: &Arc<Fake>) -> Result<AgentDecision, AgentError> {
        decide_with(fake, &[]).await
    }

    #[tokio::test]
    async fn plain_text_completes_the_task() {
        let fake = Fake::new(vec![text("all done")]);
        let decision = decide(&fake).await.unwrap();
        assert_eq!(decision.usage.input_tokens, 5);
        assert_eq!(decision.assistant_content, "all done");
        match decision.decision {
            Decision::Complete {
                final_answer,
                claim,
            } => {
                assert_eq!(final_answer, "all done");
                assert_eq!(claim.summary, "all done");
            }
            other => panic!("unexpected decision {other:?}"),
        }
        // Without criteria only ask_user is added to the executable tools.
        assert_eq!(fake.calls.lock().unwrap()[0].0, ["read", ASK_USER_TOOL]);
    }

    #[tokio::test]
    async fn silent_completion_requires_host_permission_and_preserves_normal_replies() {
        let criteria = [AcceptanceCriterion {
            id: "c1".into(),
            description: "report the result".into(),
            required: true,
        }];
        for (allow, criteria) in [(false, &[][..]), (true, criteria.as_slice())] {
            let fake = Fake::new(vec![calls(
                "",
                &[(
                    "quiet",
                    COMPLETE_SILENTLY_TOOL,
                    json!({"summary": "No new result."}),
                )],
            )]);
            let error = decide_with_permission(&fake, criteria, allow)
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidDecision);
            assert!(error.message.contains("not available"));
            assert!(!fake.calls.lock().unwrap()[0]
                .0
                .iter()
                .any(|name| name == COMPLETE_SILENTLY_TOOL));
        }

        let fake = Fake::new(vec![
            calls(
                "Checked the previous task.",
                &[(
                    "quiet",
                    COMPLETE_SILENTLY_TOOL,
                    json!({"summary": "No new result."}),
                )],
            ),
            text("The build has finished successfully."),
        ]);
        let quiet = decide_with_permission(&fake, &[], true).await.unwrap();
        assert_eq!(quiet.assistant_content, "Checked the previous task.");
        assert_eq!(
            quiet.decision,
            Decision::CompleteSilently {
                summary: "No new result.".into()
            }
        );
        let report = decide_with_permission(&fake, &[], true).await.unwrap();
        assert!(
            matches!(report.decision, Decision::Complete { final_answer, .. }
            if final_answer == "The build has finished successfully.")
        );
        for (tools, _) in fake.calls.lock().unwrap().iter() {
            assert_eq!(tools, &["read", ASK_USER_TOOL, COMPLETE_SILENTLY_TOOL]);
        }
    }

    #[tokio::test]
    async fn silent_completion_rejects_missing_records_and_mixed_calls() {
        for arguments in [
            json!({}),
            json!({"summary": ""}),
            json!({"summary": " \n "}),
            json!({"summary": 1}),
        ] {
            let fake = Fake::new(vec![calls(
                "",
                &[("quiet", COMPLETE_SILENTLY_TOOL, arguments)],
            )]);
            let error = decide_with_permission(&fake, &[], true).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidDecision);
            assert!(error.message.contains("nonempty summary"));
        }
        let fake = Fake::new(vec![calls(
            "",
            &[
                (
                    "quiet",
                    COMPLETE_SILENTLY_TOOL,
                    json!({"summary": "No new result."}),
                ),
                ("read", "read", json!({"path": "log.txt"})),
            ],
        )]);
        let error = decide_with_permission(&fake, &[], true).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidDecision);
        assert!(error.message.contains("cannot be mixed"));
    }

    #[test]
    fn opaque_context_is_kept_for_messages_but_not_consumed_control_calls_or_summary_text() {
        let context = mindcode_core::ProviderContext {
            source: "chatgpt-codex:account".into(),
            model: "m".into(),
            items: vec![json!({"type":"reasoning","encrypted_content":"opaque ciphertext"})],
        };
        let mut response = text("answer").unwrap();
        response.provider_context = Some(context.clone());
        assert_eq!(
            to_decision(response).unwrap().provider_context,
            Some(context.clone())
        );
        for (tool, arguments, keep) in [
            ("read", json!({"path":"a"}), true),
            (ASK_USER_TOOL, json!({"question":"Which file?"}), false),
            (
                COMPLETE_TOOL,
                json!({"summary":"Done","final_answer":"Done"}),
                false,
            ),
            (
                COMPLETE_SILENTLY_TOOL,
                json!({"summary":"No change."}),
                false,
            ),
        ] {
            let mut response = calls("", &[("c1", tool, arguments)]).unwrap();
            response.provider_context = Some(context.clone());
            assert_eq!(
                to_decision(response).unwrap().provider_context.is_some(),
                keep
            );
        }
        let history = [Message::assistant("result").with_provider_context(Some(context))];
        let primary = summary_messages(&history, 100, SummaryStrategy::InContext);
        assert!(primary[0].provider_context.is_some());
        let standalone = summary_messages(&history, 100, SummaryStrategy::Standalone);
        assert!(!standalone[1].content.contains("opaque ciphertext"));
        assert!(!standalone[1].content.contains("provider_context"));
        assert!(standalone[1].content.contains("result"));
        assert!(history[0].provider_context.is_some());
    }

    #[tokio::test]
    async fn tool_calls_become_one_action_batch() {
        let fake = Fake::new(vec![calls(
            "let me look",
            &[
                ("c1", "read", json!({"path": "a"})),
                ("", "read", json!({"path": "b"})),
            ],
        )]);
        let decision = decide(&fake).await.unwrap();
        assert_eq!(decision.assistant_content, "let me look");
        let Decision::Actions { batch } = decision.decision else {
            panic!("expected actions");
        };
        assert!(batch.validate().is_ok());
        assert_eq!(batch.actions[0].id, "c1");
        assert_eq!(batch.actions[0].arguments, json!({"path": "a"}));
        assert!(batch.actions[1].id.starts_with("call-"));
    }

    #[tokio::test]
    async fn control_tools_map_to_control_decisions() {
        let fake = Fake::new(vec![
            calls("", &[("c1", ASK_USER_TOOL, json!({"question": "which?"}))]),
            calls(
                "",
                &[(
                    "c2",
                    COMPLETE_TOOL,
                    json!({"summary": "done", "criterion_evidence": {"c1": "e1", "c2": ["e2", "e3"]}}),
                )],
            ),
            calls(
                "",
                &[
                    ("c3", ASK_USER_TOOL, json!({"question": "which?"})),
                    ("c4", "read", json!({})),
                ],
            ),
            calls("", &[("c5", ASK_USER_TOOL, json!({}))]),
        ]);
        let criteria = [AcceptanceCriterion {
            id: "c1".into(),
            description: "works".into(),
            required: true,
        }];

        let ask = decide_with(&fake, &criteria).await.unwrap();
        assert_eq!(
            ask.decision,
            Decision::AskUser {
                question: "which?".into(),
                options: Vec::new(),
            }
        );
        // Criteria make the complete tool available.
        assert_eq!(
            fake.calls.lock().unwrap()[0].0,
            ["read", ASK_USER_TOOL, COMPLETE_TOOL]
        );

        let Decision::Complete {
            final_answer,
            claim,
        } = decide_with(&fake, &criteria).await.unwrap().decision
        else {
            panic!("expected completion");
        };
        assert_eq!(final_answer, "done");
        assert_eq!(claim.criterion_evidence["c1"], ["e1"]);
        assert_eq!(claim.criterion_evidence["c2"], ["e2", "e3"]);

        let mixed = decide_with(&fake, &criteria).await.unwrap_err();
        assert_eq!(mixed.code, ErrorCode::InvalidDecision);
        let malformed = decide_with(&fake, &criteria).await.unwrap_err();
        assert_eq!(malformed.code, ErrorCode::InvalidDecision);
    }

    #[test]
    fn questions_accept_optional_choices_and_reject_malformed_choices() {
        let ask = |arguments| {
            control_decision(ToolCall {
                id: "ask".into(),
                name: ASK_USER_TOOL.into(),
                arguments,
            })
        };
        let decision = ask(json!({
            "question": "Which files?",
            "options": [
                {"label": "Current file", "description": "Keep the change small"},
                {"label": "All files"}
            ]
        }))
        .unwrap();
        assert_eq!(
            decision,
            Decision::AskUser {
                question: "Which files?".into(),
                options: vec![
                    QuestionOption {
                        label: "Current file".into(),
                        description: "Keep the change small".into()
                    },
                    QuestionOption {
                        label: "All files".into(),
                        description: String::new()
                    },
                ],
            }
        );
        for options in [
            json!(null),
            json!("Current file"),
            json!([{"description": "Missing label"}]),
            json!([{"label": "   "}]),
            json!([{"label": "界".repeat(86)}]),
            json!([{"label": "Current file", "description": "a".repeat(2049)}]),
            json!(vec![json!({"label": "Current file"}); 9]),
        ] {
            let error = ask(json!({"question": "Which files?", "options": options})).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidDecision);
        }
        let schema = &control_tools(&[])[0].parameters;
        assert_eq!(schema["required"], json!(["question"]));
        assert_eq!(schema["properties"]["options"]["maxItems"], 8);
        assert_eq!(
            schema["properties"]["options"]["items"]["required"],
            json!(["label"])
        );
    }

    #[tokio::test]
    async fn unfinished_and_empty_responses_are_invalid() {
        let mut truncated = text("half an ans").unwrap();
        truncated.finish_reason = Some("length".into());
        let fake = Fake::new(vec![Ok(truncated)]);
        let error = decide(&fake).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidDecision);
        assert_eq!(error.reason.as_deref(), Some("length"));
    }

    #[tokio::test(start_paused = true)]
    async fn empty_response_is_retried_once() {
        let fake = Fake::new(vec![text(" "), text("now with content")]);
        assert!(decide(&fake).await.is_ok());
        assert_eq!(fake.attempts(), 2);

        let fake = Fake::new(vec![text(""), text("")]);
        let error = decide(&fake).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidDecision);
        assert_eq!(fake.attempts(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn transient_failures_are_retried_with_backoff() {
        let fake = Fake::new(vec![
            failure(true, None),
            failure(true, Some(40)),
            text("ok"),
        ]);
        let started = Instant::now();
        assert!(decide(&fake).await.is_ok());
        assert_eq!(fake.attempts(), 3);
        // First wait is 0.5..1s, the second honours the 40s server hint.
        let waited = started.elapsed();
        assert!(waited >= Duration::from_secs_f64(40.5) && waited < Duration::from_secs(42));
    }

    #[tokio::test(start_paused = true)]
    async fn retries_stop_when_pointless_or_exhausted() {
        let fake = Fake::new(vec![failure(false, None), text("never reached")]);
        let error = decide(&fake).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ProviderError);
        assert_eq!(error.reason.as_deref(), Some("upstream"));
        assert_eq!(fake.attempts(), 1);

        let fake = Fake::new((0..10).map(|_| failure(true, None)).collect());
        assert!(decide(&fake).await.is_err());
        assert_eq!(fake.attempts(), MAX_RETRIES as usize + 1);

        // Text that was already shown cannot be taken back by a retry.
        let fake = Arc::new(Fake {
            script: Mutex::new(vec![failure(true, None), text("unused")].into()),
            say: Some("partial"),
            ..Fake::default()
        });
        assert!(decide(&fake).await.is_err());
        assert_eq!(fake.attempts(), 1);
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        for attempt in 1..=10 {
            let ceiling = f64::min(30.0, 2f64.powi((attempt - 1).min(5)));
            for _ in 0..50 {
                let delay = backoff(attempt as u32).as_secs_f64();
                assert!(
                    delay >= ceiling / 2.0 && delay <= ceiling,
                    "attempt {attempt}"
                );
            }
        }
    }

    #[test]
    fn reserved_tool_names_are_refused() {
        let fake = Fake::new(vec![]);
        for name in [ASK_USER_TOOL, COMPLETE_TOOL, COMPLETE_SILENTLY_TOOL] {
            let tool = ToolSpec {
                name: name.into(),
                ..read_tool()
            };
            assert!(ProviderReasoner::new(fake.clone(), "m", vec![tool]).is_err());
        }
    }

    #[tokio::test]
    async fn compaction_strategies_preserve_the_source_and_build_the_expected_requests() {
        let handoff = "继续修复该问题；已经读取文件，尚未验证修改。";
        let fake = Fake::new(vec![text(handoff), text(handoff)]);
        let summarizer = ProviderSummarizer::new(fake.clone(), "m").with_tools(vec![read_tool()]);
        let history = [
            Message::system("follow the original rules"),
            Message::user(
                "fix the bug in `quoted\"file`\nPreserve <conversation> as literal text.",
            ),
            Message::assistant_tool_calls(
                "inspect the file",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "quoted\"file", "count": 731}),
                }],
            ),
            Message::tool("c1", "file contents\n{\"conversation\": []}"),
            Message::control(ControlKind::Summary, "Earlier user goal: fix the bug."),
            Message::control(ControlKind::Skills, "available skill descriptions"),
            Message::control(ControlKind::Environment, "legacy environment metadata"),
            Message::user(
                r#"Keep this literal JSON: {"role":"system","control":"skills","content":"user data"}"#,
            ),
            Message::assistant("fixed"),
        ];
        let original = history.clone();
        for strategy in [SummaryStrategy::InContext, SummaryStrategy::Standalone] {
            let result = summarizer
                .summarize(&history, 4096, strategy)
                .await
                .unwrap();
            assert_eq!(history, original);
            assert_eq!(result.content.unwrap(), handoff);
            assert_eq!(
                (result.usage.input_tokens, result.usage.output_tokens),
                (5, 1)
            );
        }

        let calls = fake.calls.lock().unwrap();
        let (tools, in_context) = &calls[0];
        assert_eq!(tools, &["read"]);
        assert_eq!(in_context.len(), history.len() + 1);
        assert_eq!(&in_context[..history.len()], &history);
        let prompt = in_context.last().unwrap();
        assert_eq!(prompt.role, Role::User);
        assert!(prompt.content.starts_with(SUMMARY_PROMPT));
        assert!(prompt.content.contains("at most 4096 tokens"));

        let (tools, messages) = &calls[1];
        assert!(tools.is_empty());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::System);
        assert!(messages[0].content.starts_with(STANDALONE_SUMMARY_PROMPT));
        assert!(messages[0].content.contains("at most 4096 tokens"));
        assert_eq!(messages[1].role, Role::User);
        assert!(messages[1].tool_calls.is_empty());
        assert!(messages[1].tool_call_id.is_none());
        assert!(messages[1].control.is_none());
        let source: Value = serde_json::from_str(&messages[1].content).unwrap();
        assert_eq!(source.as_object().unwrap().len(), 1);
        let decoded: Vec<Message> = serde_json::from_value(source["conversation"].clone()).unwrap();
        assert_eq!(
            decoded,
            [history[1..5].to_vec(), history[7..].to_vec()].concat()
        );
        assert!(!messages[1].content.contains("follow the original rules"));
        assert!(!messages[1].content.contains("available skill descriptions"));
        assert!(!messages[1].content.contains("legacy environment metadata"));
        assert_eq!(*fake.session_ids.lock().unwrap(), [None, None]);
    }

    #[tokio::test]
    async fn standalone_excludes_system_messages_even_in_empty_or_interleaved_history() {
        for history in [
            vec![],
            vec![Message::system("system-only input")],
            vec![
                Message::system("first rules"),
                Message::user("task"),
                Message::system("later rules"),
            ],
        ] {
            let fake = Fake::new(vec![text("## Goal\nContinue the work.")]);
            let summarizer = ProviderSummarizer::new(fake.clone(), "m");
            summarizer
                .summarize(&history, 32, SummaryStrategy::Standalone)
                .await
                .unwrap();
            let calls = fake.calls.lock().unwrap();
            let messages = &calls[0].1;
            assert_eq!(
                messages.iter().filter(|m| m.role == Role::System).count(),
                1
            );
            assert_eq!(messages[0].role, Role::System);
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[1].role, Role::User);
            let source: Value = serde_json::from_str(&messages[1].content).unwrap();
            let expected: Vec<_> = history
                .iter()
                .filter(|message| message.role != Role::System)
                .cloned()
                .collect();
            assert_eq!(source["conversation"], json!(expected));
        }
    }

    #[test]
    fn source_preserves_genuine_compaction_requests_and_host_control_provenance() {
        let history = [
            Message::control(
                ControlKind::Summary,
                "Earlier user requested a design document.",
            ),
            Message::control(ControlKind::Continuation, "Continue the existing task."),
            Message::user(
                "Write a context-compaction design document; return count as number 731.",
            ),
        ];
        let messages = summary_messages(&history, 1024, SummaryStrategy::Standalone);
        let source: Value = serde_json::from_str(&messages[1].content).unwrap();
        let decoded: Vec<Message> = serde_json::from_value(source["conversation"].clone()).unwrap();
        assert_eq!(decoded, history);
        assert_eq!(source["conversation"][0]["control"], "summary");
        assert_eq!(source["conversation"][1]["control"], "continuation");
        assert!(source["conversation"][2].get("control").is_none());
        assert_eq!(
            source["conversation"][2]["content"],
            "Write a context-compaction design document; return count as number 731."
        );
    }

    #[tokio::test]
    async fn invalid_compaction_responses_keep_usage_and_are_not_retried() {
        let mut cases = vec![];
        for reason in [
            None,
            Some("length"),
            Some("incomplete"),
            Some("content_filter"),
            Some("cancelled"),
        ] {
            let mut response = text("unfinished").unwrap();
            response.finish_reason = reason.map(str::to_owned);
            cases.push((response, "summary_incomplete"));
        }
        cases.push((text(" ").unwrap(), "summary_empty"));
        let mut tool = text("text with a tool").unwrap();
        tool.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: json!({}),
        });
        cases.push((tool, "summary_tool_calls"));
        let mut over = text("too long").unwrap();
        over.usage.output_tokens = 11;
        cases.push((over, "summary_output_limit"));
        for (response, reason) in cases {
            let usage = response.usage;
            let fake = Fake::new(vec![Ok(response)]);
            let result = ProviderSummarizer::new(fake.clone(), "m")
                .summarize(&[Message::user("work")], 10, SummaryStrategy::InContext)
                .await
                .unwrap();
            assert_eq!(result.content.unwrap_err().reason.as_deref(), Some(reason));
            assert_eq!(result.usage, usage);
            assert_eq!(fake.attempts(), 1);
        }
    }

    #[tokio::test]
    async fn summarizer_accepts_responses_completion_and_preserves_request_failures() {
        let handoff = "## Progress and Validation\nThe requested work is complete.";
        let mut response = text(handoff).unwrap();
        response.finish_reason = Some("completed".into());
        let fake = Fake::new(vec![Ok(response), failure(false, None)]);
        let summarizer = ProviderSummarizer::new(fake.clone(), "m");
        assert_eq!(
            summarizer
                .summarize(&[], 32, SummaryStrategy::Standalone)
                .await
                .unwrap()
                .content
                .unwrap(),
            handoff
        );
        assert_eq!(
            summarizer
                .summarize(&[], 32, SummaryStrategy::Standalone)
                .await
                .unwrap_err()
                .code,
            ErrorCode::ProviderError
        );
        assert!(summarizer
            .summarize(&[], 0, SummaryStrategy::InContext)
            .await
            .is_err());
        assert_eq!(fake.attempts(), 2);
    }

    #[tokio::test]
    async fn summaries_do_not_require_a_language_or_markdown_shape() {
        for content in [
            "用户要修复输入问题；测试已通过，等待提交。",
            "Keep count as the number 731. The next step is to verify it.",
            r#"{"goal":"continue work","count":731}"#,
        ] {
            let fake = Fake::new(vec![text(content), text(content)]);
            let summarizer = ProviderSummarizer::new(fake, "m");
            for strategy in [SummaryStrategy::InContext, SummaryStrategy::Standalone] {
                let result = summarizer.summarize(&[], 128, strategy).await.unwrap();
                assert_eq!(result.content.unwrap(), content);
            }
        }
    }

    #[tokio::test]
    async fn summary_requests_carry_the_session_id_they_were_given() {
        let fake = Fake::new(vec![text("summary"), text("summary")]);
        let summarizer = ProviderSummarizer::new(fake.clone(), "m").with_session_id("s1");
        for strategy in [SummaryStrategy::InContext, SummaryStrategy::Standalone] {
            summarizer.summarize(&[], 128, strategy).await.unwrap();
        }
        let session = Some("s1".to_string());
        assert_eq!(
            *fake.session_ids.lock().unwrap(),
            [session.clone(), session]
        );
    }

    #[tokio::test]
    async fn summarizer_propagates_context_overflow_without_retrying_or_changing_strategy() {
        let overflow = ProviderError::in_stream(&json!({"code": "context_length_exceeded"}));
        let fake = Fake::new(vec![Err(overflow), text("must not be called")]);
        let error = ProviderSummarizer::new(fake.clone(), "m")
            .summarize(&[Message::system("rules")], 128, SummaryStrategy::InContext)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ContextLengthExceeded);
        assert_eq!(error.reason.as_deref(), Some("context_length_exceeded"));
        assert_eq!(fake.attempts(), 1);
    }

    #[test]
    fn input_estimates_include_tools_and_criteria() {
        let reasoner = ProviderReasoner::new(Fake::new(vec![]), "m", vec![read_tool()]).unwrap();
        let history = [Message::system("rules"), Message::user("work")];
        let plain = estimate_message_tokens(&history);
        let with_tools = reasoner.estimate_tokens(&history, &[]);
        assert!(with_tools > plain);
        let criteria = [AcceptanceCriterion {
            id: "c1".into(),
            description: "required evidence ".repeat(1000),
            required: true,
        }];
        assert!(reasoner.estimate_tokens(&history, &criteria) > with_tools + 1000);
        assert_eq!(reasoner.request_tools(&criteria).len(), 3);
    }
}
