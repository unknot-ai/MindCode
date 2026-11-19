//! Permission prompts on their way from a Run to the clients.

use crate::projection::{meta, tool_call};
use crate::team::ROOT;
use agent_client_protocol as acp;
use async_trait::async_trait;
use mindcode_core::Risk;
use mindcode_runtime::{Approver, PermissionRequest};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

pub(crate) const ALLOW: &str = "allow";
pub(crate) const REJECT: &str = "reject";

/// A Run waiting for the user's decision.
pub(crate) struct Ask {
    pub request: PermissionRequest,
    /// Dropped by the Run when it stops waiting.
    pub reply: oneshot::Sender<bool>,
}

/// Hands the Runtime's questions to the session's hub.
pub(crate) struct Gate(pub mpsc::UnboundedSender<Ask>);

#[async_trait]
impl Approver for Gate {
    async fn confirm(&self, request: &PermissionRequest) -> bool {
        let (reply, decision) = oneshot::channel();
        let ask = Ask {
            request: request.clone(),
            reply,
        };
        self.0.send(ask).is_ok() && decision.await.unwrap_or(false)
    }
}

/// The prompt as clients receive it.
pub(crate) fn prompt(
    session_id: &str,
    request: &PermissionRequest,
) -> acp::RequestPermissionRequest {
    let action = &request.action;
    let mut call = tool_call(&action.id, &action.name, &action.arguments);
    let agent = &request.context.agent_id;
    if agent != ROOT {
        call.title = format!("[{agent}] {}", call.title);
    }
    let mut notes = Vec::new();
    if request.risk == Risk::Dangerous {
        notes.push("危险操作".to_string());
    }
    if let Some(intent) = request.file_intent.as_ref().filter(|i| i.outside_workspace) {
        notes.push(format!("工作区之外的路径：{}", intent.path.display()));
    }
    let mut fields = acp::ToolCallUpdateFields::new()
        .title(call.title)
        .kind(call.kind)
        .raw_input(call.raw_input);
    if !notes.is_empty() {
        fields = fields.content(vec![acp::ToolCallContent::Content(acp::Content::new(
            notes.join("\n"),
        ))]);
    }
    acp::RequestPermissionRequest::new(
        session_id.to_string(),
        acp::ToolCallUpdate::new(action.id.clone(), fields),
        vec![
            acp::PermissionOption::new(ALLOW, "允许这一次", acp::PermissionOptionKind::AllowOnce),
            acp::PermissionOption::new(REJECT, "拒绝这一次", acp::PermissionOptionKind::RejectOnce),
        ],
    )
    // Names the prompt when clients are told that it is over.
    .meta(meta(json!({"requestId": request.request_id})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_core::{ActionContext, ActionRequest, FileIntent, FileOp};
    use serde_json::json;

    fn request(risk: Risk, file_intent: Option<FileIntent>) -> PermissionRequest {
        PermissionRequest {
            request_id: "perm-1".into(),
            context: ActionContext {
                session_id: Some("s1".into()),
                task_id: Some("t1".into()),
                run_id: "r1".into(),
                agent_id: "main".into(),
                step: 1,
            },
            action: ActionRequest {
                id: "c1".into(),
                name: "write".into(),
                arguments: json!({"path": "/etc/hosts", "content": "x"}),
                concurrency_key: None,
            },
            risk,
            file_intent,
        }
    }

    #[test]
    fn the_prompt_names_the_action_and_why_it_needs_attention() {
        let plain = serde_json::to_value(prompt("s1", &request(Risk::Write, None))).unwrap();
        assert_eq!(plain["sessionId"], "s1");
        assert_eq!(plain["toolCall"]["toolCallId"], "c1");
        assert_eq!(plain["toolCall"]["title"], "write /etc/hosts");
        assert_eq!(plain["toolCall"]["rawInput"]["content"], "x");
        assert_eq!(plain["_meta"]["mindcode"]["requestId"], "perm-1");
        assert!(plain["toolCall"].get("content").is_none());
        let options: Vec<&str> = plain["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| option["optionId"].as_str().unwrap())
            .collect();
        assert_eq!(options, [ALLOW, REJECT]);

        let outside = FileIntent {
            operation: FileOp::Write,
            raw_path: "/etc/hosts".into(),
            path: "/etc/hosts".into(),
            outside_workspace: true,
        };
        let flagged =
            serde_json::to_value(prompt("s1", &request(Risk::Dangerous, Some(outside)))).unwrap();
        assert_eq!(
            flagged["toolCall"]["content"][0]["content"]["text"],
            "危险操作\n工作区之外的路径：/etc/hosts"
        );
    }

    #[tokio::test]
    async fn only_an_explicit_yes_grants() {
        let (asks, mut asked) = mpsc::unbounded_channel();
        let gate = Gate(asks);
        let pending = request(Risk::Write, None);
        let (granted, ()) = tokio::join!(gate.confirm(&pending), async {
            asked.recv().await.unwrap().reply.send(true).unwrap();
        });
        assert!(granted);
        let (granted, ()) = tokio::join!(gate.confirm(&pending), async {
            drop(asked.recv().await.unwrap());
        });
        assert!(!granted);
        drop(asked);
        assert!(!gate.confirm(&pending).await);
    }
}
