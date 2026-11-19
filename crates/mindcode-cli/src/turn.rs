//! One prompt driven from a plain terminal: the answer goes to standard
//! output, everything else to standard error.

use agent_client_protocol::{self as acp, Agent as _};
use mindcode_acp::{ext, Owners};
use serde_json::json;
use std::cell::Cell;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::rc::Rc;
use tokio::sync::Notify;
use tokio::task::spawn_local;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

pub struct Turn {
    pub owners: Owners,
    pub workspace: PathBuf,
    /// The stored session to continue instead of starting a new one.
    pub resume: Option<String>,
    pub model: Option<String>,
    pub approval: Option<String>,
    pub prompt: String,
    /// Leave as soon as the task is under way.
    pub detach: bool,
}

struct Console {
    /// Somebody is there to answer.
    interactive: bool,
    /// Replayed history is not printed.
    quiet: Cell<bool>,
    /// Standard output ends in the middle of a line.
    midline: Cell<bool>,
    started: Notify,
}

impl Console {
    fn say(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        print!("{text}");
        let _ = std::io::stdout().flush();
        self.midline.set(!text.ends_with('\n'));
    }

    fn note(&self, text: &str) {
        if self.midline.replace(false) {
            println!();
        }
        eprintln!("{text}");
    }

    /// One line typed by the user, without the line end.
    async fn read(&self, label: &str) -> String {
        if self.midline.replace(false) {
            println!();
        }
        eprint!("{label}");
        let typed = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map(|_| line)
        });
        match typed.await {
            Ok(Ok(line)) => line.trim().to_string(),
            _ => String::new(),
        }
    }
}

struct Handler(Rc<Console>);

#[async_trait::async_trait(?Send)]
impl acp::Client for Handler {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        let title = args.tool_call.fields.title.unwrap_or_default();
        let allowed = if self.0.interactive {
            let typed = self.0.read(&format!("允许 {title}？[y/N] ")).await;
            matches!(typed.as_str(), "y" | "Y" | "yes")
        } else {
            self.0.note(&format!("已拒绝（无人审批）：{title}"));
            false
        };
        let wanted = if allowed {
            acp::PermissionOptionKind::AllowOnce
        } else {
            acp::PermissionOptionKind::RejectOnce
        };
        let outcome = match args
            .options
            .into_iter()
            .find(|option| option.kind == wanted)
        {
            Some(option) => acp::RequestPermissionOutcome::Selected(
                acp::SelectedPermissionOutcome::new(option.option_id),
            ),
            None => acp::RequestPermissionOutcome::Cancelled,
        };
        Ok(acp::RequestPermissionResponse::new(outcome))
    }

    async fn session_notification(&self, args: acp::SessionNotification) -> acp::Result<()> {
        if self.0.quiet.get() {
            return Ok(());
        }
        match args.update {
            acp::SessionUpdate::AgentMessageChunk(chunk) => {
                if let acp::ContentBlock::Text(text) = chunk.content {
                    self.0.say(&text.text);
                }
            }
            acp::SessionUpdate::ToolCall(call) => self.0.note(&format!("· {}", call.title)),
            acp::SessionUpdate::ToolCallUpdate(update)
                if update.fields.status == Some(acp::ToolCallStatus::Failed) =>
            {
                let output = update.fields.raw_output.unwrap_or_default();
                let reason = output["message"].as_str().unwrap_or("失败");
                self.0.note(&format!("  ✗ {reason}"));
            }
            _ => {}
        }
        Ok(())
    }

    async fn ext_method(&self, args: acp::ExtRequest) -> acp::Result<acp::ExtResponse> {
        if args.method.as_ref() != ext::ASK_USER {
            return Err(acp::Error::method_not_found());
        }
        let ask: ext::AskUser =
            serde_json::from_str(args.params.get()).map_err(|_| acp::Error::invalid_params())?;
        self.0.note(&ask.question);
        let answer = self.0.read("> ").await;
        let reply = if answer.is_empty() {
            json!({"cancelled": true})
        } else {
            json!({"answer": answer})
        };
        let reply =
            serde_json::value::to_raw_value(&reply).map_err(|_| acp::Error::internal_error())?;
        Ok(acp::ExtResponse::new(reply.into()))
    }

    async fn ext_notification(&self, args: acp::ExtNotification) -> acp::Result<()> {
        if args.method.as_ref() == ext::RUN {
            self.0.started.notify_one();
        }
        Ok(())
    }
}

fn told(error: acp::Error) -> String {
    error.to_string()
}

/// Runs the prompt and returns the process exit code. Has to run on a
/// `LocalSet`.
pub async fn run(turn: Turn) -> Result<u8, String> {
    let id = turn
        .resume
        .clone()
        .unwrap_or_else(mindcode_acp::new_session_id);
    let stream = turn
        .owners
        .open(&id, &turn.workspace, turn.resume.is_some())
        .await?;
    let (read, write) = stream.into_split();
    let console = Rc::new(Console {
        interactive: std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        quiet: Cell::new(true),
        midline: Cell::new(false),
        started: Notify::new(),
    });
    let (conn, io) = acp::ClientSideConnection::new(
        Handler(console.clone()),
        write.compat_write(),
        read.compat(),
        |future| {
            spawn_local(future);
        },
    );
    spawn_local(io);

    let mut hello = acp::InitializeRequest::new(acp::ProtocolVersion::V1);
    // Without the extension a question ends the turn instead of waiting.
    if console.interactive && !turn.detach {
        let meta = json!({"mindcode": {"interactions": 1}});
        hello = hello.meta(meta.as_object().cloned().unwrap_or_default());
    }
    conn.initialize(hello).await.map_err(told)?;
    if turn.resume.is_some() {
        let request = acp::LoadSessionRequest::new(id.clone(), turn.workspace.clone());
        conn.load_session(request).await.map_err(told)?;
    } else {
        let request = acp::NewSessionRequest::new(turn.workspace.clone());
        conn.new_session(request).await.map_err(told)?;
    }
    for (option, value) in [("model", turn.model), ("permissions", turn.approval)] {
        if let Some(value) = value {
            let request = acp::SetSessionConfigOptionRequest::new(id.clone(), option, value);
            conn.set_session_config_option(request)
                .await
                .map_err(told)?;
        }
    }
    console.quiet.set(false);

    let prompt = conn.prompt(acp::PromptRequest::new(
        id.clone(),
        vec![turn.prompt.into()],
    ));
    tokio::pin!(prompt);
    let mut cancelling = false;
    let outcome = loop {
        tokio::select! {
            outcome = &mut prompt => break outcome,
            _ = console.started.notified(), if turn.detach => {
                println!("{id}");
                eprintln!("任务已在后台运行。查看：mindcode task list；接管：mindcode --resume {id}");
                return Ok(0);
            }
            _ = tokio::signal::ctrl_c() => {
                if cancelling {
                    return Err("已中断，任务可能仍在收尾".into());
                }
                cancelling = true;
                console.note("正在取消…");
                conn.cancel(acp::CancelNotification::new(id.clone())).await.map_err(told)?;
            }
        }
    };
    if console.midline.replace(false) {
        println!();
    }
    match outcome.map_err(told)?.stop_reason {
        acp::StopReason::EndTurn => {
            // A question nobody was there to answer ends the turn as well.
            let params = serde_json::value::to_raw_value(&json!({})).map_err(|e| e.to_string())?;
            let status = conn
                .ext_method(acp::ExtRequest::new(ext::STATUS, params.into()))
                .await
                .map_err(told)?;
            let status: ext::Status =
                serde_json::from_str(status.0.get()).map_err(|e| e.to_string())?;
            if status
                .task
                .is_some_and(|task| task.status == "WAITING_INPUT")
            {
                eprintln!("回答：mindcode --resume {id} \"<回答>\"");
                return Ok(1);
            }
            Ok(0)
        }
        acp::StopReason::Cancelled => {
            eprintln!("已取消");
            Ok(130)
        }
        acp::StopReason::MaxTurnRequests => {
            eprintln!("继续：mindcode --resume {id} \"继续\"");
            Ok(1)
        }
        other => {
            eprintln!("本轮未完成：{other:?}");
            Ok(1)
        }
    }
}
