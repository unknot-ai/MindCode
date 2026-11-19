//! Tools of MCP servers, offered to the agent as `mcp_<server>_<tool>`.
//! Servers are child processes that speak MCP on standard input and output.

mod client;
mod config;

pub use config::{read_config, ServerConfig};

use async_trait::async_trait;
use client::{Client, Failure};
use mindcode_core::{ActionContext, ExecOutcome, PreparedAction, Risk, ToolSpec};
use mindcode_tools::{failure, Plan, Tool};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A server has this long to start and to list its tools.
const START_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PAGES: usize = 16;
const MAX_TOOLS: usize = 128;
const MAX_RESULT_BYTES: usize = 1024 * 1024;
const MAX_ERROR_CHARS: usize = 1024;

/// A tool nobody vouches for changes things unless it says otherwise.
fn risk(annotations: &Value) -> Risk {
    if annotations["destructiveHint"] == true {
        Risk::Dangerous
    } else if annotations["readOnlyHint"] == true {
        Risk::ReadOnly
    } else {
        Risk::Write
    }
}

/// The text a failed call explains itself with.
fn complaint(result: &Value) -> String {
    let texts: Vec<&str> = result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .collect();
    let text: String = texts
        .join(" ")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_ERROR_CHARS)
        .collect();
    if text.trim().is_empty() {
        "the tool reported an error".into()
    } else {
        text
    }
}

struct McpTool {
    client: Arc<Client>,
    server: String,
    /// The tool's name on its server.
    name: String,
    spec: ToolSpec,
    risk: Risk,
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn plan(&self, _: &ActionContext, _: &Value) -> Result<Plan, String> {
        Ok(Plan {
            // What the server says about its tools is a hint, not a promise.
            requires_confirmation: true,
            ..Plan::new(self.risk)
        })
    }

    async fn call(&self, _: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let params = json!({"name": self.name, "arguments": prepared.action.arguments});
        let result = match self.client.request("tools/call", params).await {
            Ok(result) => result,
            Err(Failure::Disconnected) => {
                let message = format!("MCP server {} is not running", self.server);
                return failure("mcp_disconnected", message);
            }
            // The call is never repeated here: it may have taken effect.
            Err(Failure::Unanswered) => {
                let message = format!(
                    "MCP server {} went away before it answered; whether {} took effect \
                     is unknown, do not repeat it without checking",
                    self.server, self.name
                );
                return failure("mcp_outcome_unknown", message);
            }
            Err(Failure::Refused(reason)) => return failure("mcp_error", reason),
        };
        if result["isError"] == true {
            return failure("mcp_tool_error", complaint(&result));
        }
        if result.to_string().len() > MAX_RESULT_BYTES {
            let message = format!(
                "the result has more than {MAX_RESULT_BYTES} bytes and was dropped; the \
                 call itself went through, do not repeat it without checking"
            );
            return failure("mcp_result_too_large", message);
        }
        ExecOutcome::ok(result)
    }
}

/// Starts one server and lists its tools. Tools that cannot be offered are
/// reported and left out.
async fn connect(config: &ServerConfig) -> Result<(Vec<Arc<dyn Tool>>, Vec<String>), String> {
    let client = Arc::new(Client::start(config).await?);
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    let mut problems = Vec::new();
    let mut names = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let params = match &cursor {
            Some(cursor) => json!({"cursor": cursor}),
            None => json!({}),
        };
        let page = client
            .request("tools/list", params)
            .await
            .map_err(|failure| format!("cannot list the tools: {failure:?}"))?;
        for tool in page["tools"].as_array().into_iter().flatten() {
            let name = tool["name"].as_str().unwrap_or_default();
            let public = format!("mcp_{}_{name}", config.name);
            let usable = !name.is_empty()
                && public.len() <= 64
                && public
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            if !usable || !names.insert(name.to_string()) || tools.len() >= MAX_TOOLS {
                problems.push(format!("tool {name:?} cannot be offered"));
                continue;
            }
            let description = match tool["description"].as_str().map(str::trim) {
                Some(description) if !description.is_empty() => description.to_string(),
                _ => format!("Tool {name} of MCP server {}.", config.name),
            };
            let parameters = match &tool["inputSchema"] {
                schema @ Value::Object(_) => schema.clone(),
                _ => json!({"type": "object", "properties": {}}),
            };
            tools.push(Arc::new(McpTool {
                client: client.clone(),
                server: config.name.clone(),
                name: name.to_string(),
                spec: ToolSpec {
                    name: public,
                    description,
                    parameters,
                },
                risk: risk(&tool["annotations"]),
            }));
        }
        cursor = page["nextCursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            return Ok((tools, problems));
        }
    }
    problems.push(format!(
        "only the first {MAX_PAGES} pages of tools are offered"
    ));
    Ok((tools, problems))
}

/// The tools of every server configured in `mcp.json`, and what went wrong.
/// The servers are started side by side; one that fails only costs its own
/// tools. A server runs for as long as one of its tools is kept.
pub async fn load(config: &Path) -> (Vec<Arc<dyn Tool>>, Vec<String>) {
    load_within(config, START_TIMEOUT).await
}

async fn load_within(config: &Path, patience: Duration) -> (Vec<Arc<dyn Tool>>, Vec<String>) {
    let (servers, mut problems) = read_config(config);
    let starting: Vec<_> = servers
        .into_iter()
        .map(|server| {
            tokio::spawn(async move {
                let connected = tokio::time::timeout(patience, connect(&server)).await;
                (server.name, connected)
            })
        })
        .collect();
    let mut tools = Vec::new();
    for starting in starting {
        let Ok((name, connected)) = starting.await else {
            continue;
        };
        match connected {
            Ok(Ok((offered, complaints))) => {
                tools.extend(offered);
                problems.extend(
                    complaints
                        .into_iter()
                        .map(|problem| format!("MCP server {name}: {problem}")),
                );
            }
            Ok(Err(reason)) => problems.push(format!("MCP server {name}: {reason}")),
            Err(_) => problems.push(format!("MCP server {name}: did not start in time")),
        }
    }
    (tools, problems)
}

#[cfg(test)]
mod tests;
