use crate::registry::validate_arguments;
use crate::ToolRegistry;
use async_trait::async_trait;
use mindcode_core::{
    ActionContext, ActionExecutor, ActionRequest, AgentError, ErrorCode, ExecOutcome,
    ExecutionPermit, PreparedAction,
};
use std::sync::Arc;

/// Runs registered tools on behalf of the runtime.
pub struct ToolExecutor {
    registry: Arc<ToolRegistry>,
}

impl ToolExecutor {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self { registry }
    }
}

fn rejected(reason: &str, message: impl Into<String>) -> AgentError {
    AgentError::recoverable(ErrorCode::ActionRejected, message).with_reason(reason)
}

#[async_trait]
impl ActionExecutor for ToolExecutor {
    fn prepare(
        &self,
        ctx: &ActionContext,
        action: &ActionRequest,
    ) -> Result<PreparedAction, AgentError> {
        let Some((spec, tool)) = self.registry.get(&action.name) else {
            return Err(AgentError::recoverable(
                ErrorCode::ActionUnsupported,
                format!("unknown tool: {}", action.name),
            )
            .with_reason("unknown_tool"));
        };
        validate_arguments(&spec.parameters, &action.arguments)
            .map_err(|message| rejected("invalid_arguments", message))?;
        let plan = tool
            .plan(ctx, &action.arguments)
            .map_err(|message| rejected("invalid_arguments", message))?;
        let mut action = action.clone();
        if action.concurrency_key.is_none() {
            action.concurrency_key = plan.concurrency_key;
        }
        Ok(PreparedAction {
            action,
            risk: plan.risk,
            file_intent: plan.file_intent,
            requires_confirmation: plan.requires_confirmation,
            timeout: plan.timeout,
        })
    }

    async fn execute(
        &self,
        ctx: &ActionContext,
        prepared: &PreparedAction,
        permit: ExecutionPermit,
    ) -> ExecOutcome {
        let action = &prepared.action;
        if !permit.covers(&ctx.run_id, &action.id) {
            return ExecOutcome::fail(rejected(
                "permit_mismatch",
                "the permit was issued for a different action",
            ));
        }
        let Some((_, tool)) = self.registry.get(&action.name) else {
            return ExecOutcome::fail(rejected("unknown_tool", "the tool is no longer available"));
        };
        // What was authorized must still be what is about to happen, e.g. a
        // path must not have been redirected through a new symlink meanwhile.
        match tool.plan(ctx, &action.arguments) {
            Ok(plan) if plan.file_intent == prepared.file_intent && plan.risk <= prepared.risk => {}
            _ => {
                return ExecOutcome::fail(rejected(
                    "target_changed",
                    "the target of this action changed after it was authorized",
                ))
            }
        }
        tool.call(ctx, prepared).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Plan, Tool};
    use mindcode_core::{FileIntent, FileOp, Risk, ToolSpec};
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Reports whatever target is currently configured.
    struct Probe {
        target: Mutex<PathBuf>,
    }

    #[async_trait]
    impl Tool for Probe {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "probe".into(),
                description: "test tool".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                    "additionalProperties": false,
                }),
            }
        }

        fn plan(&self, _: &ActionContext, arguments: &Value) -> Result<Plan, String> {
            let raw = arguments["path"].as_str().unwrap();
            if raw.is_empty() {
                return Err("path must not be empty".into());
            }
            Ok(Plan {
                file_intent: Some(FileIntent {
                    operation: FileOp::Read,
                    raw_path: raw.into(),
                    path: self.target.lock().unwrap().clone(),
                    outside_workspace: false,
                }),
                concurrency_key: Some("probe-key".into()),
                ..Plan::new(Risk::ReadOnly)
            })
        }

        async fn call(&self, _: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
            ExecOutcome::ok(json!({"path": prepared.file_intent.as_ref().unwrap().path}))
        }
    }

    fn setup() -> (ToolExecutor, Arc<Probe>, ActionContext) {
        let probe = Arc::new(Probe {
            target: Mutex::new(PathBuf::from("/ws/a")),
        });
        let mut registry = ToolRegistry::new();
        registry.register(probe.clone()).unwrap();
        assert!(registry.register(probe.clone()).is_err());
        let ctx = ActionContext {
            run_id: "r1".into(),
            ..ActionContext::default()
        };
        (ToolExecutor::new(Arc::new(registry)), probe, ctx)
    }

    fn action(name: &str, arguments: Value) -> ActionRequest {
        ActionRequest {
            id: "a1".into(),
            name: name.into(),
            arguments,
            concurrency_key: None,
        }
    }

    #[test]
    fn prepare_rejects_unknown_tools_and_bad_arguments() {
        let (executor, _, ctx) = setup();
        let unknown = executor
            .prepare(&ctx, &action("nope", json!({})))
            .unwrap_err();
        assert_eq!(unknown.code, ErrorCode::ActionUnsupported);
        assert!(unknown.recoverable);

        for arguments in [json!({}), json!({"path": 1}), json!({"path": ""})] {
            let error = executor
                .prepare(&ctx, &action("probe", arguments))
                .unwrap_err();
            assert_eq!(error.reason.as_deref(), Some("invalid_arguments"));
        }

        let prepared = executor
            .prepare(&ctx, &action("probe", json!({"path": "a"})))
            .unwrap();
        assert_eq!(prepared.risk, Risk::ReadOnly);
        assert_eq!(
            prepared.action.concurrency_key.as_deref(),
            Some("probe-key")
        );
    }

    #[tokio::test]
    async fn execute_requires_a_matching_permit_and_an_unchanged_target() {
        let (executor, probe, ctx) = setup();
        let prepared = executor
            .prepare(&ctx, &action("probe", json!({"path": "a"})))
            .unwrap();

        let ok = executor
            .execute(&ctx, &prepared, ExecutionPermit::issue("r1", "a1"))
            .await;
        assert!(ok.ok);
        assert_eq!(ok.result["path"], "/ws/a");

        let foreign = executor
            .execute(&ctx, &prepared, ExecutionPermit::issue("r1", "other"))
            .await;
        assert_eq!(
            foreign.error.unwrap().reason.as_deref(),
            Some("permit_mismatch")
        );

        *probe.target.lock().unwrap() = PathBuf::from("/etc/passwd");
        let moved = executor
            .execute(&ctx, &prepared, ExecutionPermit::issue("r1", "a1"))
            .await;
        assert_eq!(
            moved.error.unwrap().reason.as_deref(),
            Some("target_changed")
        );
    }
}
