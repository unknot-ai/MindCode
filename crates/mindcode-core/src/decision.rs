use crate::{ActionBatch, ProviderContext, QuestionOption};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cached_input_tokens += other.cached_input_tokens;
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCriterion {
    pub id: String,
    pub description: String,
    #[serde(default = "default_required")]
    pub required: bool,
}

fn default_required() -> bool {
    true
}

/// The model's statement that the task is done, with the evidence it relies on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionClaim {
    pub summary: String,
    /// Criterion id to the evidence ids that satisfy it.
    #[serde(default)]
    pub criterion_evidence: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Decision {
    Actions {
        batch: ActionBatch,
    },
    AskUser {
        question: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<QuestionOption>,
    },
    Complete {
        final_answer: String,
        claim: CompletionClaim,
    },
    /// Finish an eligible default heartbeat without a user-facing reply.
    CompleteSilently {
        summary: String,
    },
}

impl Decision {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Decision::Actions { .. } => "actions",
            Decision::AskUser { .. } => "ask_user",
            Decision::Complete { .. } => "complete",
            Decision::CompleteSilently { .. } => "complete_silently",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentDecision {
    pub decision: Decision,
    /// The text the model wrote in this turn. A plain answer is both this
    /// text and the final answer of its completion.
    #[serde(default)]
    pub assistant_content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_context: Option<ProviderContext>,
    #[serde(default)]
    pub usage: Usage,
}

impl AgentDecision {
    pub fn new(decision: Decision) -> Self {
        Self {
            decision,
            assistant_content: String::new(),
            provider_context: None,
            usage: Usage::default(),
        }
    }

    /// The model answered in plain text.
    pub fn complete(final_answer: impl Into<String>) -> Self {
        let final_answer = final_answer.into();
        Self {
            assistant_content: final_answer.clone(),
            ..Self::new(Decision::Complete {
                claim: CompletionClaim {
                    summary: final_answer.clone(),
                    criterion_evidence: BTreeMap::new(),
                },
                final_answer,
            })
        }
    }
}
