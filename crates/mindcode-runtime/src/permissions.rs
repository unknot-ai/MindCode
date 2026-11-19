use async_trait::async_trait;
use mindcode_core::{
    new_id, ActionContext, ActionRequest, AgentError, ErrorCode, ExecutionPermit, FileIntent,
    PreparedAction, Risk,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// Allow everything within the hard limits without asking.
    FullAccept,
    /// Ask before writes, dangerous actions and anything outside the workspace.
    AskUser,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PermissionConfig {
    pub mode: ApprovalMode,
    pub approval_timeout: Duration,
    /// Hard limit applied before the mode; `None` allows every tool.
    pub allowed_tools: Option<BTreeSet<String>>,
    /// Hard limit applied before the mode.
    pub allowed_risks: BTreeSet<Risk>,
}

impl PermissionConfig {
    pub fn new(mode: ApprovalMode) -> Self {
        Self {
            mode,
            approval_timeout: Duration::from_secs(120),
            allowed_tools: None,
            allowed_risks: BTreeSet::from([Risk::ReadOnly, Risk::Write, Risk::Dangerous]),
        }
    }

    /// Never modifies anything: only read-only actions pass the hard limit.
    pub fn read_only() -> Self {
        Self {
            allowed_risks: BTreeSet::from([Risk::ReadOnly]),
            ..Self::new(ApprovalMode::FullAccept)
        }
    }
}

#[derive(Clone, Debug)]
pub struct PermissionRequest {
    pub request_id: String,
    pub context: ActionContext,
    pub action: ActionRequest,
    pub risk: Risk,
    pub file_intent: Option<FileIntent>,
}

/// Asks the user. Only an explicit `true` grants; the controller owns the deadline.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn confirm(&self, request: &PermissionRequest) -> bool;
}

pub struct PermissionController {
    config: PermissionConfig,
    approver: Option<Arc<dyn Approver>>,
}

fn denied(message: impl Into<String>, reason: &str) -> AgentError {
    AgentError::recoverable(ErrorCode::ActionRejected, message).with_reason(reason)
}

impl PermissionController {
    pub fn new(config: PermissionConfig, approver: Option<Arc<dyn Approver>>) -> Self {
        Self { config, approver }
    }

    pub fn config(&self) -> &PermissionConfig {
        &self.config
    }

    pub fn needs_confirmation(&self, prepared: &PreparedAction) -> bool {
        self.config.mode == ApprovalMode::AskUser
            && (prepared.requires_confirmation
                || prepared.risk != Risk::ReadOnly
                || prepared
                    .file_intent
                    .as_ref()
                    .is_some_and(|f| f.outside_workspace))
    }

    /// Hard limits first, then the user if the mode requires it. Success
    /// yields the one-time permit that executing the action consumes.
    pub async fn authorize(
        &self,
        ctx: &ActionContext,
        prepared: &PreparedAction,
    ) -> Result<ExecutionPermit, AgentError> {
        let action = &prepared.action;
        if let Some(allowed) = &self.config.allowed_tools {
            if !allowed.contains(&action.name) {
                return Err(denied(
                    format!("tool {} is not allowed by policy", action.name),
                    "policy_denied",
                ));
            }
        }
        if !self.config.allowed_risks.contains(&prepared.risk) {
            return Err(denied(
                format!("risk {:?} is not allowed by policy", prepared.risk),
                "policy_denied",
            ));
        }
        if self.needs_confirmation(prepared) {
            let Some(approver) = &self.approver else {
                return Err(denied(
                    "approval is required but nobody can be asked",
                    "approval_unavailable",
                ));
            };
            let request = PermissionRequest {
                request_id: new_id("perm"),
                context: ctx.clone(),
                action: action.clone(),
                risk: prepared.risk,
                file_intent: prepared.file_intent.clone(),
            };
            let answer =
                tokio::time::timeout(self.config.approval_timeout, approver.confirm(&request));
            match answer.await {
                Ok(true) => {}
                Ok(false) => return Err(denied("the user denied this action", "user_denied")),
                Err(_) => return Err(denied("approval timed out", "approval_timeout")),
            }
        }
        Ok(ExecutionPermit::issue(&ctx.run_id, &action.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    struct Fixed(Option<bool>);

    #[async_trait]
    impl Approver for Fixed {
        async fn confirm(&self, _: &PermissionRequest) -> bool {
            match self.0 {
                Some(answer) => answer,
                None => std::future::pending().await,
            }
        }
    }

    fn prepared(name: &str, risk: Risk) -> PreparedAction {
        PreparedAction {
            action: ActionRequest {
                id: "a1".into(),
                name: name.into(),
                arguments: json!({}),
                concurrency_key: None,
            },
            risk,
            file_intent: None,
            requires_confirmation: false,
            timeout: Default::default(),
        }
    }

    fn ctx() -> ActionContext {
        ActionContext {
            run_id: "r1".into(),
            ..Default::default()
        }
    }

    fn controller(config: PermissionConfig, answer: Option<Option<bool>>) -> PermissionController {
        let approver = answer.map(|a| Arc::new(Fixed(a)) as Arc<dyn Approver>);
        PermissionController::new(config, approver)
    }

    async fn reason(controller: &PermissionController, prepared: &PreparedAction) -> String {
        let error = controller.authorize(&ctx(), prepared).await.unwrap_err();
        assert!(error.recoverable);
        error.reason.unwrap()
    }

    #[tokio::test]
    async fn full_accept_never_asks_but_respects_hard_limits() {
        let open = controller(PermissionConfig::new(ApprovalMode::FullAccept), None);
        let permit = open
            .authorize(&ctx(), &prepared("command", Risk::Dangerous))
            .await
            .unwrap();
        assert!(permit.covers("r1", "a1"));

        let read_only = controller(PermissionConfig::read_only(), None);
        assert!(read_only
            .authorize(&ctx(), &prepared("read", Risk::ReadOnly))
            .await
            .is_ok());
        assert_eq!(
            reason(&read_only, &prepared("write", Risk::Write)).await,
            "policy_denied"
        );

        let mut config = PermissionConfig::new(ApprovalMode::FullAccept);
        config.allowed_tools = Some(BTreeSet::from(["read".to_string()]));
        let limited = controller(config, None);
        assert_eq!(
            reason(&limited, &prepared("edit", Risk::ReadOnly)).await,
            "policy_denied"
        );
    }

    #[test]
    fn ask_user_predicate() {
        let ask = controller(PermissionConfig::new(ApprovalMode::AskUser), None);
        assert!(!ask.needs_confirmation(&prepared("read", Risk::ReadOnly)));
        assert!(ask.needs_confirmation(&prepared("write", Risk::Write)));

        let mut outside = prepared("read", Risk::ReadOnly);
        outside.file_intent = Some(FileIntent {
            operation: mindcode_core::FileOp::Read,
            raw_path: "/etc/hosts".into(),
            path: PathBuf::from("/etc/hosts"),
            outside_workspace: true,
        });
        assert!(ask.needs_confirmation(&outside));

        let mut forced = prepared("read", Risk::ReadOnly);
        forced.requires_confirmation = true;
        assert!(ask.needs_confirmation(&forced));
    }

    #[tokio::test(start_paused = true)]
    async fn ask_user_outcomes() {
        let config = PermissionConfig::new(ApprovalMode::AskUser);
        let write = prepared("write", Risk::Write);

        let nobody = controller(config.clone(), None);
        assert_eq!(reason(&nobody, &write).await, "approval_unavailable");

        let granted = controller(config.clone(), Some(Some(true)));
        assert!(granted.authorize(&ctx(), &write).await.is_ok());

        let refused = controller(config.clone(), Some(Some(false)));
        assert_eq!(reason(&refused, &write).await, "user_denied");

        let silent = controller(config, Some(None));
        assert_eq!(reason(&silent, &write).await, "approval_timeout");
    }
}
