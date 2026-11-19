use crate::{
    interaction::{Question, QuestionOption, RunIdentity},
    permission::Permission,
    Launch,
};
use agent_client_protocol::{self as acp, Agent as _};
use futures::{future::LocalBoxFuture, StreamExt, TryStreamExt};
use std::{cell::RefCell, process::Stdio, rc::Rc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::{mpsc, oneshot, watch},
};
use tokio_util::compat::TokioAsyncWriteCompatExt;

pub(crate) enum Command {
    Prompt(String),
    NewSession,
    LoadSession(String),
    ListSessions(u64),
    SetConfig {
        id: String,
        value: String,
        draft: String,
    },
    Cancel,
    Shutdown,
    Enqueue {
        id: String,
        text: String,
    },
    SendNow(String),
    ResumeQueue,
    Compact,
    Heartbeat(Option<bool>),
    Login(crate::login::Request),
}

pub(crate) enum Event {
    Heartbeat {
        session_id: String,
        result: Result<serde_json::Value, String>,
    },
    LoginSupported(bool),
    AwaitingLogin,
    Login {
        request: u64,
        result: Result<serde_json::Value, String>,
    },
    LoginConfigured(Vec<acp::SessionConfigOption>),
    Ready {
        id: String,
        model: String,
        interactions: bool,
        load_session: bool,
        list_sessions: bool,
        restored: bool,
        history: Vec<acp::SessionNotification>,
        config_options: Vec<acp::SessionConfigOption>,
        compaction_supported: bool,
        compaction: Option<crate::compaction::Status>,
    },
    Permission(Box<Permission>),
    /// The agent needs no answer to this permission request any more.
    PermissionClosed(String),
    Question(Box<Question>),
    Run(Option<RunIdentity>),
    BackgroundStarted,
    Steered {
        id: String,
        result: Result<(), String>,
    },
    Enqueued(String),
    QueuedStarted {
        id: String,
        text: String,
    },
    QueueError {
        id: String,
        error: String,
    },
    SessionError(String),
    Sessions {
        request: u64,
        result: Result<Vec<acp::SessionInfo>, String>,
    },
    Configured {
        draft: String,
        result: Result<Vec<acp::SessionConfigOption>, String>,
    },
    Update(Box<acp::SessionNotification>),
    Finished(Result<acp::PromptResponse, String>),
    Disconnected(String),
    Compaction(crate::compaction::Status),
    Compacted(Result<crate::compaction::Status, String>),
}

struct Session {
    id: Option<acp::SessionId>,
    active: bool,
    generation: u64,
    followup: bool,
    changing: bool,
    deferred: Vec<acp::SessionNotification>,
    cancelled: watch::Sender<u64>,
    interactions: bool,
    run: Option<RunIdentity>,
    questions: std::collections::HashSet<String>,
    load_session: bool,
    list_sessions: bool,
    loading: Option<Loading>,
    compaction_supported: bool,
    compaction: crate::compaction::Tracker,
    compaction_pending: bool,
    compaction_request_id: Option<String>,
    compaction_paused: bool,
    deferred_compaction: Vec<(String, crate::compaction::Status)>,
}

const MAX_REPLAY_BYTES: usize = 32 * 1024 * 1024;
const MAX_REPLAY_UPDATES: usize = 65_536;

struct Loading {
    id: acp::SessionId,
    history: Vec<acp::SessionNotification>,
    bytes: usize,
    error: Option<String>,
}

impl Loading {
    fn push(&mut self, notification: acp::SessionNotification) {
        if self.error.is_some() {
            return;
        }
        let bytes =
            serde_json::to_vec(&notification).map_or(MAX_REPLAY_BYTES + 1, |value| value.len());
        if self.bytes.saturating_add(bytes) > MAX_REPLAY_BYTES
            || self.history.len() >= MAX_REPLAY_UPDATES
        {
            self.error =
                Some("The restored history is too large to display; previous session kept".into());
            self.history.clear();
            return;
        }
        self.bytes += bytes;
        self.history.push(notification);
    }
}

impl Session {
    fn new() -> Self {
        Self {
            id: None,
            active: false,
            generation: 0,
            followup: false,
            changing: true,
            deferred: vec![],
            cancelled: watch::channel(0).0,
            interactions: false,
            run: None,
            questions: std::collections::HashSet::new(),
            load_session: false,
            list_sessions: false,
            loading: None,
            compaction_supported: false,
            compaction: crate::compaction::Tracker::default(),
            compaction_pending: false,
            compaction_request_id: None,
            compaction_paused: false,
            deferred_compaction: vec![],
        }
    }

    fn begin_load(&mut self, id: acp::SessionId) {
        self.changing = true;
        self.deferred.clear();
        self.deferred_compaction.clear();
        self.loading = Some(Loading {
            id,
            history: vec![],
            bytes: 0,
            error: None,
        });
    }

    fn abort_change(&mut self) {
        self.changing = false;
        self.loading = None;
        self.deferred.clear();
        self.deferred_compaction.clear();
    }

    fn end_turn(&mut self) {
        self.active = false;
        self.followup = false;
        self.run = None;
        self.questions.clear();
        self.cancelled
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    fn compacting(&self) -> bool {
        self.compaction_pending || self.compaction.active()
    }

    fn compaction_cancellable(&self) -> bool {
        self.compacting()
            && !self.compaction.latest.as_ref().is_some_and(|status| {
                !status.active() && self.compaction_request_id.as_deref() == Some(&status.id)
            })
    }

    fn compaction_notification(
        &mut self,
        params: &serde_json::Value,
    ) -> Option<crate::compaction::Status> {
        let id = params.get("sessionId")?.as_str()?;
        let status = crate::compaction::Status::parse(params)?;
        if self.id.as_ref().map(|id| id.0.as_ref()) != Some(id) && self.changing {
            if self.deferred_compaction.len() < 128 {
                self.deferred_compaction.push((id.into(), status));
            }
            return None;
        }
        if self.id.as_ref().map(|id| id.0.as_ref()) != Some(id)
            || !self.compaction_supported
            || !self.compaction.apply(status.clone())
        {
            return None;
        }
        self.compaction_paused |= status.failed();
        if self.compaction_pending && status.active() {
            self.compaction_request_id = Some(status.id.clone());
        }
        Some(status)
    }

    fn run_notification(&mut self, params: &serde_json::Value) -> Option<Option<RunIdentity>> {
        let automatic = params.get("automatic").and_then(|v| v.as_bool()) == Some(true);
        if !self.interactions
            || (!self.active && !automatic)
            || self.id.as_ref().map(|id| id.0.as_ref())
                != params.get("sessionId").and_then(|v| v.as_str())
        {
            return None;
        }
        let run = if params.get("taskId").is_some_and(|v| v.is_null()) {
            None
        } else {
            Some(RunIdentity::parse(params)?)
        };
        if automatic && run.is_some() && self.run != run {
            self.generation = self.generation.wrapping_add(1);
            self.followup = true;
            self.active = true;
        }
        if self.run != run {
            self.cancelled
                .send_modify(|generation| *generation = generation.wrapping_add(1));
            self.questions.clear();
            self.run = run.clone();
        }
        Some(run)
    }

    /// The permission request of this session that `_mindcode/permission_closed` names.
    fn permission_closed(&self, params: &serde_json::Value) -> Option<String> {
        let session = params.get("sessionId").and_then(|v| v.as_str());
        if self.id.as_ref().map(|id| id.0.as_ref()) != session {
            return None;
        }
        let request = params.get("requestId").and_then(|v| v.as_str())?;
        Some(request.to_owned())
    }

    fn begin_turn(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.active = true;
        self.generation
    }

    fn notification(
        &mut self,
        notification: acp::SessionNotification,
    ) -> Option<acp::SessionNotification> {
        if let Some(loading) = &mut self.loading {
            if loading.id == notification.session_id {
                loading.push(notification);
            }
            return None;
        }
        if self.id.as_ref() == Some(&notification.session_id) {
            return Some(notification);
        }
        // Agents may advertise commands before replying to session/new.
        if self.changing
            && matches!(
                notification.update,
                acp::SessionUpdate::AvailableCommandsUpdate(_)
                    | acp::SessionUpdate::ConfigOptionUpdate(_)
                    | acp::SessionUpdate::UsageUpdate(_)
            )
        {
            self.deferred.retain(|n| {
                n.session_id != notification.session_id
                    || std::mem::discriminant(&n.update)
                        != std::mem::discriminant(&notification.update)
            });
            if self.deferred.len() < 16 {
                self.deferred.push(notification);
            }
        }
        None
    }
}

struct Client {
    session: Rc<RefCell<Session>>,
    events: mpsc::Sender<Event>,
}

#[async_trait::async_trait(?Send)]
impl acp::Client for Client {
    async fn ext_method(&self, args: acp::ExtRequest) -> acp::Result<acp::ExtResponse> {
        if args.method.as_ref() != "mindcode/ask_user" {
            return Err(acp::Error::method_not_found());
        }
        let cancelled = || {
            acp::ExtResponse::new(
                serde_json::value::to_raw_value(&serde_json::json!({"cancelled":true}))
                    .expect("JSON literal")
                    .into(),
            )
        };
        let Ok(params) = serde_json::from_str::<serde_json::Value>(args.params.get()) else {
            return Ok(cancelled());
        };
        let Some(run) = RunIdentity::parse(&params) else {
            return Ok(cancelled());
        };
        let Some(request_id) = params
            .get("requestId")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty() && id.len() <= 1024)
        else {
            return Ok(cancelled());
        };
        let Some(question) = params
            .get("question")
            .and_then(|v| v.as_str())
            .filter(|text| !crate::state::clean(text).trim().is_empty() && text.len() <= 64 * 1024)
        else {
            return Ok(cancelled());
        };
        let Some(options) = QuestionOption::parse(params.get("options")) else {
            return Ok(cancelled());
        };
        let mut ended = {
            let mut session = self.session.borrow_mut();
            if !session.interactions
                || !session.active
                || session.run.as_ref() != Some(&run)
                || session.id.as_ref().map(|id| id.0.as_ref())
                    != params.get("sessionId").and_then(|v| v.as_str())
                || session.questions.len() >= 1024
                || !session.questions.insert(request_id.into())
            {
                return Ok(cancelled());
            }
            session.cancelled.subscribe()
        };
        let (response, receive) = oneshot::channel();
        let event = Event::Question(Box::new(
            Question::new(run, question.into(), response).with_options(options),
        ));
        tokio::select! {
            biased;
            _ = ended.changed() => return Ok(cancelled()),
            sent = self.events.send(event) => if sent.is_err() { return Ok(cancelled()); },
        }
        let answer = tokio::select! {
            biased;
            _ = ended.changed() => None,
            answer = receive => answer.ok().flatten(),
        };
        Ok(
            match answer.filter(|text| !text.trim().is_empty() && text.len() <= 64 * 1024) {
                Some(answer) => acp::ExtResponse::new(
                    serde_json::value::to_raw_value(&serde_json::json!({"answer": answer}))
                        .expect("JSON string")
                        .into(),
                ),
                None => cancelled(),
            },
        )
    }

    async fn ext_notification(&self, _: acp::ExtNotification) -> acp::Result<()> {
        // The reader applies run identity notifications before dispatching requests.
        Ok(())
    }

    async fn request_permission(
        &self,
        request: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        let cancelled = acp::RequestPermissionOutcome::Cancelled;
        let mut ended = {
            let session = self.session.borrow();
            let mut ids = std::collections::HashSet::new();
            if !session.active
                || session.id.as_ref() != Some(&request.session_id)
                || request.options.is_empty()
                || request.options.len() > 64
                || request.options.iter().any(|o| {
                    o.option_id.0.is_empty()
                        || crate::state::clean(&o.name).trim().is_empty()
                        || !ids.insert(&o.option_id)
                })
            {
                return Ok(acp::RequestPermissionResponse::new(cancelled));
            }
            session.cancelled.subscribe()
        };
        let ids: Vec<_> = request
            .options
            .iter()
            .map(|o| o.option_id.clone())
            .collect();
        let (response, receive) = oneshot::channel();
        let event = Event::Permission(Box::new(Permission::new(request, response)));
        tokio::select! {
            biased;
            _ = ended.changed() => return Ok(acp::RequestPermissionResponse::new(cancelled)),
            sent = self.events.send(event) => if sent.is_err() {
                return Ok(acp::RequestPermissionResponse::new(cancelled));
            },
        }
        let outcome = tokio::select! {
            biased;
            _ = ended.changed() => cancelled,
            outcome = receive => match outcome {
                Ok(acp::RequestPermissionOutcome::Selected(choice)) if ids.contains(&choice.option_id) => acp::RequestPermissionOutcome::Selected(choice),
                _ => cancelled,
            },
        };
        Ok(acp::RequestPermissionResponse::new(outcome))
    }

    async fn session_notification(&self, _: acp::SessionNotification) -> acp::Result<()> {
        Ok(())
    }
}

async fn activate_session(
    response: acp::NewSessionResponse,
    session: &RefCell<Session>,
    events: &mpsc::Sender<Event>,
) -> Result<acp::SessionId, String> {
    let id = response.session_id;
    let metadata = response.meta.as_ref().and_then(|m| m.get("mindcode"));
    let compaction_supported = metadata
        .and_then(|m| m.get("compaction"))
        .and_then(|v| v.as_u64())
        == Some(1);
    let compaction = metadata
        .and_then(|m| m.get("compactionStatus"))
        .and_then(crate::compaction::Status::parse);
    let model = response
        .meta
        .as_ref()
        .and_then(|m| m.get("mindcode"))
        .and_then(|m| m.get("model"))
        .and_then(|v| v.as_str())
        .unwrap_or("Agent")
        .to_string();
    let (history, restored, deferred, interactions, load_session, list_sessions) = {
        let mut session = session.borrow_mut();
        let loading = session.loading.take();
        session.end_turn();
        session.changing = false;
        let (history, restored) = if let Some(loading) = loading {
            session.deferred.clear();
            if loading.id != id {
                return Err(
                    "The restore response belongs to another session; previous session kept".into(),
                );
            }
            if let Some(error) = loading.error {
                return Err(error);
            }
            (loading.history, true)
        } else {
            (vec![], false)
        };
        session.id = Some(id.clone());
        session.compaction_supported = compaction_supported;
        session.compaction = crate::compaction::Tracker::default();
        session.compaction_pending = false;
        session.compaction_request_id = None;
        session.compaction_paused = false;
        if compaction_supported {
            if let Some(status) = compaction {
                session.compaction.apply(status);
            }
            let deferred = std::mem::take(&mut session.deferred_compaction);
            for (_, status) in deferred
                .into_iter()
                .filter(|(target, _)| target == id.0.as_ref())
            {
                session.compaction.apply(status);
            }
        } else {
            session.deferred_compaction.clear();
        }
        session.compaction_paused = session
            .compaction
            .latest
            .as_ref()
            .is_some_and(crate::compaction::Status::failed);
        (
            history,
            restored,
            std::mem::take(&mut session.deferred),
            session.interactions,
            session.load_session,
            session.list_sessions,
        )
    };
    let compaction = session.borrow().compaction.latest.clone();
    events
        .send(Event::Ready {
            id: id.to_string(),
            model,
            interactions,
            load_session,
            list_sessions,
            restored,
            history,
            config_options: response.config_options.unwrap_or_default(),
            compaction_supported,
            compaction,
        })
        .await
        .map_err(|_| "the TUI has closed".to_string())?;
    for update in deferred.into_iter().filter(|n| n.session_id == id) {
        events
            .send(Event::Update(Box::new(update)))
            .await
            .map_err(|_| "the TUI has closed".to_string())?;
    }
    Ok(id)
}

enum Reply {
    Prompt(u64, Result<acp::PromptResponse, String>),
    Session(Result<acp::NewSessionResponse, String>),
    Load(Result<acp::NewSessionResponse, LoadError>),
    Config(SettingReply),
    Compact(acp::SessionId, CompactReply),
}

enum LoadError {
    Failed(String),
    Unknown,
}

impl LoadError {
    fn message(self) -> String {
        match self {
            Self::Failed(error) => error,
            Self::Unknown => {
                "Restore timed out; the outcome is unknown and the connection was closed".into()
            }
        }
    }
}

struct HistoryReply {
    request: u64,
    result: Result<Vec<acp::SessionInfo>, String>,
}

async fn fetch_sessions(
    connection: &acp::ClientSideConnection,
    workspace: std::path::PathBuf,
) -> Result<Vec<acp::SessionInfo>, String> {
    let mut request = acp::ListSessionsRequest::new().cwd(workspace);
    let mut cursors = std::collections::HashSet::new();
    let mut ids = std::collections::HashSet::new();
    let mut sessions = Vec::new();
    loop {
        let page = connection
            .list_sessions(request.clone())
            .await
            .map_err(|error| error.to_string())?;
        sessions.extend(
            page.sessions
                .into_iter()
                .filter(|info| ids.insert(info.session_id.clone())),
        );
        let Some(cursor) = page.next_cursor else {
            return Ok(sessions);
        };
        if !cursors.insert(cursor.clone()) {
            return Err("The session list returned a repeated page cursor".into());
        }
        request.cursor = Some(cursor);
    }
}

async fn load_session(
    connection: &acp::ClientSideConnection,
    id: acp::SessionId,
    workspace: std::path::PathBuf,
) -> Result<acp::NewSessionResponse, LoadError> {
    match tokio::time::timeout(
        Duration::from_secs(15),
        connection.load_session(acp::LoadSessionRequest::new(id.clone(), workspace)),
    )
    .await
    {
        Ok(Ok(response)) => Ok(acp::NewSessionResponse::new(id)
            .meta(response.meta)
            .config_options(response.config_options)),
        Ok(Err(error)) => Err(LoadError::Failed(error.to_string())),
        Err(_) => Err(LoadError::Unknown),
    }
}

pub(crate) async fn run(
    launch: Launch,
    commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
) {
    if let Err(error) = connect(launch, commands, events.clone()).await {
        let _ = events.send(Event::Disconnected(error)).await;
    }
}

async fn initialize_connection(
    connection: &acp::ClientSideConnection,
    session: &Rc<RefCell<Session>>,
) -> Result<bool, String> {
    let initialized = connection
        .initialize(
            acp::InitializeRequest::new(acp::ProtocolVersion::V1)
                .meta(
                    serde_json::json!({"mindcode":{"interactions":1,"questionOptions":1}})
                        .as_object()
                        .expect("JSON object")
                        .clone(),
                )
                .client_info(acp::Implementation::new(
                    "mindcode-tui",
                    env!("CARGO_PKG_VERSION"),
                )),
        )
        .await
        .map_err(|error| error.to_string())?;
    if initialized.protocol_version != acp::ProtocolVersion::V1 {
        return Err("The agent does not support ACP v1".into());
    }
    let mut session = session.borrow_mut();
    session.interactions = initialized
        .meta
        .as_ref()
        .and_then(|meta| meta.get("mindcode"))
        .and_then(|meta| meta.get("interactions"))
        .and_then(|value| value.as_u64())
        == Some(1);
    session.load_session = initialized.agent_capabilities.load_session;
    session.list_sessions = initialized
        .agent_capabilities
        .session_capabilities
        .list
        .is_some();
    Ok(initialized
        .meta
        .as_ref()
        .and_then(|meta| meta.get("mindcode"))
        .and_then(|meta| meta.get("auth"))
        .and_then(|value| value.as_u64())
        == Some(1))
}

async fn auth_rpc(
    connection: &acp::ClientSideConnection,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let key = params["key"].as_str().map(str::to_string);
    let params = serde_json::value::to_raw_value(&params).map_err(|_| "Invalid login request")?;
    let response = tokio::time::timeout(
        timeout,
        connection.ext_method(acp::ExtRequest::new("mindcode/auth", params.into())),
    )
    .await
    .map_err(|_| "Login request timed out; retry when ready".to_string())?
    .map_err(|error| {
        let message = error.to_string();
        match key {
            Some(key) if !key.is_empty() => message.replace(&key, "[redacted]"),
            _ => message,
        }
    })?;
    serde_json::from_str(response.0.get()).map_err(|_| "Invalid login response".into())
}

struct LoginReply {
    request: u64,
    result: Result<serde_json::Value, String>,
    session: Option<acp::NewSessionResponse>,
    settings: Option<Vec<acp::SessionConfigOption>>,
    unknown: bool,
}

async fn login_request(
    connection: Rc<acp::ClientSideConnection>,
    session: Rc<RefCell<Session>>,
    workspace: std::path::PathBuf,
    resume: Option<String>,
    request: crate::login::Request,
) -> LoginReply {
    use crate::login::Operation;
    let timeout = if matches!(request.operation, Operation::Wait { .. }) {
        300
    } else {
        45
    };
    let mut reply = LoginReply {
        request: request.id,
        result: auth_rpc(
            &connection,
            request.operation.params(),
            Duration::from_secs(timeout),
        )
        .await,
        session: None,
        settings: None,
        unknown: false,
    };
    if reply.result.is_err() {
        return reply;
    }
    if let Operation::Select { provider, model } = request.operation {
        let current = session.borrow().id.clone();
        if let Some(id) = current {
            let setting = send_setting(
                &connection,
                id,
                "model".into(),
                format!("{provider}/{model}"),
                String::new(),
            )
            .await;
            reply.unknown = setting.unknown;
            match setting.result {
                Ok(options) => reply.settings = Some(options),
                Err(error) => reply.result = Err(error),
            }
        } else {
            match tokio::time::timeout(
                Duration::from_secs(15),
                open_initial_session(&connection, &session, workspace, resume),
            )
            .await
            {
                Ok(Ok(response)) => reply.session = Some(response),
                Ok(Err(LoadError::Failed(error))) => {
                    session.borrow_mut().abort_change();
                    reply.result = Err(error);
                }
                Ok(Err(LoadError::Unknown)) | Err(_) => {
                    reply.unknown = true;
                    reply.result = Err(
                        "Session initialization timed out; reconnect to inspect the session".into(),
                    );
                }
            }
        }
    }
    reply
}

async fn open_initial_session(
    connection: &acp::ClientSideConnection,
    session: &Rc<RefCell<Session>>,
    workspace: std::path::PathBuf,
    resume: Option<String>,
) -> Result<acp::NewSessionResponse, LoadError> {
    if let Some(id) = resume {
        if !session.borrow().load_session {
            return Err(LoadError::Failed(
                "The agent cannot restore sessions; no new session was created".into(),
            ));
        }
        if !crate::state::valid_session_id(&id) {
            return Err(LoadError::Failed("Invalid session ID".into()));
        }
        session.borrow_mut().begin_load(id.clone().into());
        load_session(connection, id.into(), workspace).await
    } else {
        session.borrow_mut().changing = true;
        connection
            .new_session(acp::NewSessionRequest::new(workspace))
            .await
            .map_err(|error| LoadError::Failed(error.to_string()))
    }
}

async fn connect(
    launch: Launch,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
) -> Result<(), String> {
    let mut child = tokio::process::Command::new(&launch.program)
        .args(&launch.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Could not start the agent: {e}"))?;
    let outgoing = child
        .stdin
        .take()
        .ok_or("Agent stdin unavailable")?
        .compat_write();
    let stdout = child.stdout.take().ok_or("Agent stdout unavailable")?;
    let mut stderr = child.stderr.take().ok_or("Agent stderr unavailable")?;
    let diagnostics = Rc::new(RefCell::new(Vec::<u8>::new()));
    let captured = diagnostics.clone();
    let stderr_task = tokio::task::spawn_local(async move {
        let mut buffer = [0; 4096];
        while let Ok(n) = stderr.read(&mut buffer).await {
            if n == 0 {
                break;
            }
            let mut captured = captured.borrow_mut();
            captured.extend_from_slice(&buffer[..n]);
            if captured.len() > 8192 {
                let excess = captured.len() - 8192;
                captured.drain(..excess);
            }
        }
    });
    let session = Rc::new(RefCell::new(Session::new()));
    let (frames, receiver) = mpsc::channel(8);
    let current_session = session.clone();
    let updates = events.clone();
    let (activity, mut activity_changes) = watch::channel(0_u64);
    // SDK notification handlers are spawned separately from response delivery.
    // Queue UI updates in wire order before forwarding responses to the SDK.
    let reader_task = tokio::task::spawn_local(async move {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut frame = Vec::new();
            match (&mut reader)
                .take(8 * 1024 * 1024)
                .read_until(b'\n', &mut frame)
                .await
            {
                Ok(0) => break,
                Ok(n) if n == 8 * 1024 * 1024 => {
                    let _ = frames
                        .send(Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "ACP frame exceeds 8 MiB",
                        )))
                        .await;
                    break;
                }
                Err(error) => {
                    let _ = frames.send(Err(error)).await;
                    break;
                }
                Ok(_) => {}
            }
            if let Ok(message) = serde_json::from_slice::<serde_json::Value>(&frame) {
                if message["jsonrpc"] == "2.0"
                    && message["method"] == "_mindcode/compaction"
                    && message.get("id").is_none()
                {
                    let status = current_session
                        .borrow_mut()
                        .compaction_notification(&message["params"]);
                    if let Some(status) = status {
                        if updates.send(Event::Compaction(status)).await.is_err() {
                            break;
                        }
                        activity.send_modify(|n| *n = n.wrapping_add(1));
                    }
                }
                if message["jsonrpc"] == "2.0"
                    && message["method"] == "session/update"
                    && message.get("id").is_none()
                {
                    if let Ok(notification) = serde_json::from_value::<acp::SessionNotification>(
                        message["params"].clone(),
                    ) {
                        let notification = current_session.borrow_mut().notification(notification);
                        if let Some(notification) = notification {
                            if updates
                                .send(Event::Update(Box::new(notification)))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                if message["jsonrpc"] == "2.0"
                    && message["method"] == "_mindcode/run"
                    && message.get("id").is_none()
                {
                    let (run, automatic) = {
                        let mut session = current_session.borrow_mut();
                        let generation = session.generation;
                        let run = session.run_notification(&message["params"]);
                        (run, generation != session.generation)
                    };
                    if automatic {
                        if updates.send(Event::BackgroundStarted).await.is_err() {
                            break;
                        }
                        activity.send_modify(|n| *n = n.wrapping_add(1));
                    }
                    if let Some(run) = run {
                        if updates.send(Event::Run(run)).await.is_err() {
                            break;
                        }
                    }
                }
                if message["jsonrpc"] == "2.0"
                    && message["method"] == "_mindcode/permission_closed"
                    && message.get("id").is_none()
                {
                    let closed = current_session
                        .borrow()
                        .permission_closed(&message["params"]);
                    if let Some(request) = closed {
                        if updates
                            .send(Event::PermissionClosed(request))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            if frames.send(Ok(frame)).await.is_err() {
                break;
            }
        }
    });
    let incoming = futures::stream::unfold(receiver, |mut receiver| async {
        receiver.recv().await.map(|frame| (frame, receiver))
    })
    .boxed_local()
    .into_async_read();
    let client = Client {
        session: session.clone(),
        events: events.clone(),
    };
    let (connection, io) = acp::ClientSideConnection::new(client, outgoing, incoming, |future| {
        tokio::task::spawn_local(future);
    });
    let connection = Rc::new(connection);
    let mut io = tokio::task::spawn_local(io);
    let result = async {
        let handshake = async {
            let login_supported = initialize_connection(&connection, &session).await?;
            if login_supported {
                let status = auth_rpc(&connection, serde_json::json!({"action":"status"}), Duration::from_secs(10)).await?;
                if status["ready"].as_bool() != Some(true) {
                    return Ok::<_, String>((login_supported, None));
                }
            }
            let response = open_initial_session(&connection, &session, launch.workspace.clone(), launch.resume_session.clone()).await.map_err(LoadError::message)?;
            Ok((login_supported, Some(response)))
        };
        let (login_supported, response) = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(15), handshake) => result.map_err(|_| "Timed out connecting to the agent".to_string())??,
            _ = commands.recv() => return Ok(()),
        };
        if login_supported { let _ = events.send(Event::LoginSupported(true)).await; }
        let mut id = if let Some(response) = response {
            activate_session(response, &session, &events).await?
        } else {
            session.borrow_mut().changing = false;
            let _ = events.send(Event::AwaitingLogin).await;
            acp::SessionId::new("")
        };
        let mut login: Option<LocalBoxFuture<'static, LoginReply>> = None;
        let mut pending: Option<LocalBoxFuture<'static, Reply>> = None;
        let mut steering: Option<LocalBoxFuture<'static, SteeringReply>> = None;
        let mut listing: Option<LocalBoxFuture<'static, HistoryReply>> = None;
        let mut queued: std::collections::VecDeque<(String, String)> = std::collections::VecDeque::new();
        let mut promoted: Option<(usize, (String, String))> = None;
        let mut paused = false;
        loop {
            if login.is_none() && pending.is_none() && steering.is_none() && session.borrow().followup && !session.borrow().changing {
                let generation = {
                    let mut session = session.borrow_mut();
                    session.followup = false;
                    session.generation
                };
                let connection = connection.clone();
                let id = id.clone();
                pending = Some(Box::pin(async move {
                    Reply::Prompt(generation, follow_task(&connection, id).await)
                }));
            }
            if login.is_none() && session.borrow().id.is_some() && pending.is_none() && steering.is_none() && !paused && !session.borrow().changing && !session.borrow().active && !session.borrow().compacting() && !session.borrow().compaction_paused {
                if let Some((input_id, text)) = queued.pop_front() {
                    let _ = events.send(Event::QueuedStarted { id: input_id, text: text.clone() }).await;
                    let connection = connection.clone();
                    let request = acp::PromptRequest::new(id.clone(), vec![text.into()]);
                    let generation = session.borrow_mut().begin_turn();
                    pending = Some(Box::pin(async move { Reply::Prompt(generation, connection.prompt(request).await.map_err(|e| e.to_string())) }));
                }
            }
            tokio::select! {
                // Poll the prompt before a queued cancel, so its request reaches the wire first.
                biased;
                reply = async { login.as_mut().expect("pending login").await }, if login.is_some() => {
                    login = None;
                    if reply.unknown { return Err("The session outcome is unknown; reconnect to inspect the session".into()); }
                    let mut result = reply.result;
                    if let Some(response) = reply.session {
                        match activate_session(response, &session, &events).await {
                            Ok(active) => id = active,
                            Err(error) => result = Err(error),
                        }
                    }
                    if let Some(options) = reply.settings { let _ = events.send(Event::LoginConfigured(options)).await; }
                    let _ = events.send(Event::Login { request: reply.request, result }).await;
                }
                response = async { pending.as_mut().expect("pending request").await }, if pending.is_some() => {
                    pending = None;
                    match response {
                        Reply::Prompt(generation, response) => {
                            if generation != session.borrow().generation { continue; }
                            paused |= !matches!(&response, Ok(response) if response.stop_reason == acp::StopReason::EndTurn);
                            session.borrow_mut().end_turn();
                            let _ = events.send(Event::Finished(response)).await;
                        }
                        Reply::Session(Ok(response)) => { id = activate_session(response, &session, &events).await?; }
                        Reply::Session(Err(error)) => {
                            session.borrow_mut().abort_change();
                            let _ = events.send(Event::SessionError(error)).await;
                        }
                        Reply::Load(Ok(response)) => match activate_session(response, &session, &events).await {
                            Ok(loaded) => id = loaded,
                            Err(error) => { let _ = events.send(Event::SessionError(error)).await; }
                        },
                        Reply::Load(Err(LoadError::Failed(error))) => {
                            session.borrow_mut().abort_change();
                            let _ = events.send(Event::SessionError(error)).await;
                        }
                        Reply::Load(Err(LoadError::Unknown)) => return Err("Restore timed out; the outcome is unknown and the connection was closed".into()),
                        Reply::Config(reply) => {
                            session.borrow_mut().changing = false;
                            if reply.unknown { return Err("The agent did not confirm the setting; its state is unknown and the connection was closed".into()); }
                            let _ = events.send(Event::Configured { draft: reply.draft, result: reply.result }).await;
                        }
                        Reply::Compact(target, reply) => {
                            if session.borrow().id.as_ref() != Some(&target) { continue; }
                            if reply.unknown { return Err("Compaction outcome unknown; reconnect to inspect the session before retrying".into()); }
                            session.borrow_mut().compaction_pending = false;
                            session.borrow_mut().compaction_request_id = None;
                            match &reply.result {
                                Ok(status) => { session.borrow_mut().compaction.apply(status.clone()); }
                                Err(_) => { paused = true; session.borrow_mut().compaction_paused = true; }
                            }
                            let _ = events.send(Event::Compacted(reply.result)).await;
                        }
                    }
                }
                changed = activity_changes.changed() => {
                    if changed.is_err() { return Err("ACP connection closed".into()); }
                },
                reply = async { steering.as_mut().expect("pending steering").await }, if steering.is_some() => {
                    steering = None;
                    if let Some((position, message)) = promoted.take() {
                        if reply.result.is_err() && !reply.close_connection {
                            queued.insert(position.min(queued.len()), message);
                        }
                    }
                    if reply.close_connection { return Err("The agent did not respond to the send-now request; connection closed".into()); }
                    let _ = events.send(Event::Steered { id: reply.id, result: reply.result }).await;
                }
                reply = async { listing.as_mut().expect("pending history list").await }, if listing.is_some() => {
                    listing = None;
                    let _ = events.send(Event::Sessions { request: reply.request, result: reply.result }).await;
                }
                command = commands.recv() => match command {
                    Some(Command::Heartbeat(enabled)) => {
                        let Some(target) = session.borrow().id.clone() else { continue; };
                        let connection = connection.clone();
                        let events = events.clone();
                        tokio::task::spawn_local(async move {
                            let params = serde_json::value::to_raw_value(&serde_json::json!({"sessionId": target, "enabled": enabled})).expect("heartbeat request");
                            let result = match tokio::time::timeout(Duration::from_secs(10), connection.ext_method(acp::ExtRequest::new("mindcode/heartbeat", params.into()))).await {
                                Ok(Ok(response)) => serde_json::from_str(response.0.get()).map_err(|e| e.to_string()),
                                Ok(Err(error)) => Err(error.to_string()),
                                Err(_) => Err("Heartbeat request timed out; reopen /heartbeat to inspect its state before retrying".into()),
                            };
                            let _ = events.send(Event::Heartbeat { session_id: target.to_string(), result }).await;
                        });
                    }
                    Some(Command::Login(request)) => {
                        let cancelling = matches!(request.operation, crate::login::Operation::Cancel { .. });
                        if !login_supported || (!cancelling && (pending.is_some() || steering.is_some() || session.borrow().active || session.borrow().compacting())) {
                            let _ = events.send(Event::Login { request: request.id, result: Err("Finish the current operation before logging in".into()) }).await;
                            continue;
                        }
                        login = Some(Box::pin(login_request(connection.clone(), session.clone(), launch.workspace.clone(), launch.resume_session.clone(), request)));
                    }
                    Some(Command::Prompt(_) | Command::NewSession | Command::LoadSession(_) | Command::SetConfig { .. } | Command::Compact | Command::Enqueue { .. } | Command::SendNow(_) | Command::ResumeQueue) if login.is_some() || session.borrow().id.is_none() => {
                        let _ = events.send(Event::SessionError("Finish /login and select a model first; input kept".into())).await;
                    }
                    Some(Command::Compact) if pending.is_none() && steering.is_none() && !session.borrow().active && !session.borrow().compacting() && !session.borrow().changing => {
                        if !session.borrow().compaction_supported {
                            let _ = events.send(Event::Compacted(Err("This session does not support context compaction".into()))).await;
                            continue;
                        }
                        session.borrow_mut().compaction_pending = true;
                        session.borrow_mut().compaction_request_id = None;
                        let connection = connection.clone();
                        let target = id.clone();
                        pending = Some(Box::pin(async move {
                            let reply = compact_context(&connection, target.clone()).await;
                            Reply::Compact(target, reply)
                        }));
                    }
                    Some(Command::Compact) => {
                        let _ = events.send(Event::Compacted(Err("The session is busy; wait before compacting".into()))).await;
                    }
                    Some(Command::ListSessions(request)) => {
                        let connection = connection.clone();
                        let workspace = launch.workspace.clone();
                        let supported = session.borrow().list_sessions;
                        listing = Some(Box::pin(async move {
                            let result = if supported {
                                match tokio::time::timeout(Duration::from_secs(10), fetch_sessions(&connection, workspace)).await {
                                    Ok(result) => result,
                                    Err(_) => Err("Timed out loading saved sessions".into()),
                                }
                            } else {
                                Err("This agent cannot list saved sessions".into())
                            };
                            HistoryReply { request, result }
                        }));
                    }
                    Some(Command::Prompt(text)) if pending.is_none() && !session.borrow().active && !session.borrow().compacting() => {
                        paused = false;
                        session.borrow_mut().compaction_paused = false;
                        let connection = connection.clone();
                        let request = acp::PromptRequest::new(id.clone(), vec![text.into()]);
                        let generation = session.borrow_mut().begin_turn();
                        pending = Some(Box::pin(async move { Reply::Prompt(generation, connection.prompt(request).await.map_err(|e| e.to_string())) }));
                    }
                    Some(Command::NewSession) if pending.is_none() && !session.borrow().active && !session.borrow().compacting() => {
                        session.borrow_mut().changing = true;
                        let connection = connection.clone();
                        let request = acp::NewSessionRequest::new(launch.workspace.clone());
                        pending = Some(Box::pin(async move {
                            Reply::Session(match tokio::time::timeout(Duration::from_secs(15), connection.new_session(request)).await {
                                Ok(result) => result.map_err(|e| e.to_string()),
                                Err(_) => Err("Timed out starting a new session; previous session kept".into()),
                            })
                        }));
                    }
                    Some(Command::LoadSession(target)) if pending.is_none() && !session.borrow().active && !session.borrow().compacting() => {
                        if !session.borrow().load_session || !crate::state::valid_session_id(&target) {
                            let _ = events.send(Event::SessionError("This agent cannot restore sessions, or the session ID is invalid".into())).await;
                            continue;
                        }
                        session.borrow_mut().begin_load(target.clone().into());
                        let connection = connection.clone();
                        let workspace = launch.workspace.clone();
                        pending = Some(Box::pin(async move {
                            Reply::Load(load_session(&connection, target.into(), workspace).await)
                        }));
                    }
                    Some(Command::SetConfig { id: config_id, value, draft }) if pending.is_none() && steering.is_none() && !session.borrow().active && !session.borrow().compacting() => {
                        session.borrow_mut().changing = true;
                        let connection = connection.clone();
                        let session_id = id.clone();
                        pending = Some(Box::pin(async move { Reply::Config(send_setting(&connection, session_id, config_id, value, draft).await) }));
                    }
                    Some(Command::SetConfig { draft, .. }) => {
                        let _ = events.send(Event::Configured { draft, result: Err("The session is still running or being changed".into()) }).await;
                    }
                    Some(Command::Prompt(_) | Command::NewSession | Command::LoadSession(_)) => {}
                    Some(Command::Enqueue { id: input_id, text }) => {
                        if queued.len() >= 16 || text.trim().is_empty() || text.len() > 64 * 1024 {
                            let _ = events.send(Event::QueueError { id: input_id, error: "The message is empty or too long, or the queue is full".into() }).await;
                        } else {
                            queued.push_back((input_id.clone(), text));
                            let _ = events.send(Event::Enqueued(input_id)).await;
                        }
                    }
                    Some(Command::ResumeQueue) => { if !session.borrow().compacting() { paused = false; session.borrow_mut().compaction_paused = false; } },
                    Some(Command::SendNow(input_id)) => {
                        let run = {
                            let session = session.borrow();
                            (session.interactions && session.active && !session.compacting() && steering.is_none()).then(|| session.run.clone()).flatten()
                        };
                        let position = queued.iter().position(|(id, _)| id == &input_id);
                        let (Some(run), Some(position)) = (run, position) else {
                            let _ = events.send(Event::Steered { id: input_id, result: Err("The message is already being handled, or it cannot be sent now".into()) }).await;
                            continue;
                        };
                        let message = queued.remove(position).expect("queued input");
                        let text = message.1.clone();
                        promoted = Some((position, message));
                        let connection = connection.clone();
                        let ended = session.borrow().cancelled.subscribe();
                        let id = id.clone();
                        steering = Some(Box::pin(async move { send_steering(&connection, id, run, text, input_id, ended).await }));
                    }
                    Some(Command::Cancel) => {
                        paused = true;
                        let active = session.borrow().active || session.borrow().compaction_cancellable();
                        session.borrow_mut().end_turn();
                        if active { connection.cancel(acp::CancelNotification::new(id.clone())).await.map_err(|e| e.to_string())?; }
                    }
                    // Leaving only disconnects: the session goes on with its task.
                    Some(Command::Shutdown) | None => break,
                },
                result = &mut io => return Err(format!("ACP connection closed: {result:?}")),
            }
        }
        Ok(())
    }.await;
    session.borrow_mut().end_turn();
    // Closing the protocol pipes ends the agent process; the session lives elsewhere.
    io.abort();
    reader_task.abort();
    let _ = reader_task.await;
    drop(connection);
    if !io.is_finished() {
        let _ = io.await;
    }
    let status = match tokio::time::timeout(Duration::from_secs(35), child.wait()).await {
        Ok(status) => status.map_err(|e| e.to_string()),
        Err(_) => {
            let _ = child.kill().await;
            Err("The agent did not exit in time".into())
        }
    };
    let _ = stderr_task.await;
    let diagnostics = String::from_utf8_lossy(&diagnostics.borrow())
        .trim()
        .to_string();
    result
        .and_then(|()| match status {
            Ok(status) if status.success() => Ok(()),
            other => Err(format!("The agent exited abnormally: {other:?}")),
        })
        .map_err(|error| {
            if diagnostics.is_empty() {
                error
            } else {
                format!("{error}\n{diagnostics}")
            }
        })
}

struct CompactReply {
    result: Result<crate::compaction::Status, String>,
    unknown: bool,
}

async fn compact_context(
    connection: &acp::ClientSideConnection,
    id: acp::SessionId,
) -> CompactReply {
    let params = serde_json::value::to_raw_value(&serde_json::json!({"sessionId": id}))
        .expect("JSON request");
    match tokio::time::timeout(
        Duration::from_secs(150),
        connection.ext_method(acp::ExtRequest::new("mindcode/compact", params.into())),
    )
    .await
    {
        Ok(Ok(response)) => {
            let status = serde_json::from_str::<serde_json::Value>(response.0.get())
                .ok()
                .and_then(|value| crate::compaction::Status::parse(&value))
                .filter(|status| status.state == crate::compaction::State::Finished);
            CompactReply {
                unknown: status.is_none(),
                result: status
                    .ok_or_else(|| "The agent returned an invalid compaction result".into()),
            }
        }
        Ok(Err(error)) => CompactReply {
            result: Err(error.to_string()),
            unknown: false,
        },
        Err(_) => CompactReply {
            result: Err("Compaction timed out; its outcome is unknown".into()),
            unknown: true,
        },
    }
}

struct SteeringReply {
    id: String,
    result: Result<(), String>,
    close_connection: bool,
}

async fn follow_task(
    connection: &acp::ClientSideConnection,
    id: acp::SessionId,
) -> Result<acp::PromptResponse, String> {
    let params = serde_json::value::to_raw_value(&serde_json::json!({"sessionId": id}))
        .map_err(|error| error.to_string())?;
    let response = connection
        .ext_method(acp::ExtRequest::new("mindcode/follow", params.into()))
        .await
        .map_err(|error| error.to_string())?;
    serde_json::from_str(response.0.get()).map_err(|error| error.to_string())
}

struct SettingReply {
    draft: String,
    result: Result<Vec<acp::SessionConfigOption>, String>,
    unknown: bool,
}

async fn send_setting(
    connection: &acp::ClientSideConnection,
    session: acp::SessionId,
    id: String,
    value: String,
    draft: String,
) -> SettingReply {
    let request = acp::SetSessionConfigOptionRequest::new(session, id.clone(), value.clone());
    let (result, unknown) = match tokio::time::timeout(
        Duration::from_secs(15),
        connection.set_session_config_option(request),
    )
    .await
    {
        Ok(Ok(response)) => {
            let valid = crate::settings::parse(response.config_options.clone())
                .iter()
                .any(|setting| setting.id == id && setting.current == value);
            if valid {
                (Ok(response.config_options), false)
            } else {
                (
                    Err("The agent returned a setting that differs from the request".into()),
                    true,
                )
            }
        }
        Ok(Err(error)) => (Err(error.to_string()), false),
        Err(_) => (
            Err("The setting request timed out; the outcome is unknown".into()),
            true,
        ),
    };
    SettingReply {
        draft,
        result,
        unknown,
    }
}

async fn send_steering(
    connection: &acp::ClientSideConnection,
    id: acp::SessionId,
    run: RunIdentity,
    text: String,
    input_id: String,
    mut ended: watch::Receiver<u64>,
) -> SteeringReply {
    let params = serde_json::value::to_raw_value(&serde_json::json!({"sessionId":id,"taskId":run.task_id,"runNumber":run.run_number,"text":text,"inputId":input_id})).expect("JSON request");
    let request = connection.ext_method(acp::ExtRequest::new("mindcode/steer", params.into()));
    tokio::pin!(request);
    let response = tokio::select! {
        biased;
        response = &mut request => Some(response),
        _ = ended.changed() => tokio::time::timeout(Duration::from_secs(2), &mut request).await.ok(),
        _ = tokio::time::sleep(Duration::from_secs(15)) => None,
    };
    let close_connection = response.is_none();
    let result = match response {
        Some(Ok(response)) => match serde_json::from_str::<serde_json::Value>(response.0.get()) {
            Ok(value) if value.get("queued").and_then(|v| v.as_bool()) == Some(true) => Ok(()),
            _ => Err("The agent did not confirm it accepted the message".into()),
        },
        Some(Err(error)) => Err(error.to_string()),
        None => Err("The agent did not respond; whether it accepted the message is unknown and the connection was closed".into()),
    };
    SteeringReply {
        id: input_id,
        result,
        close_connection,
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    #[tokio::test]
    async fn history_pages_keep_the_workspace_and_reject_cursor_cycles() {
        tokio::task::LocalSet::new().run_until(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                for cyclic in [false, true] {
                    let (tui, agent) = tokio::io::duplex(1 << 16);
                    let (incoming, outgoing) = tokio::io::split(tui);
                    let (events, _updates) = mpsc::channel(16);
                    let session = Rc::new(RefCell::new(Session::new()));
                    let (connection, io) = acp::ClientSideConnection::new(
                        Client { session: session.clone(), events }, outgoing.compat_write(), incoming.compat(),
                        |future| { tokio::task::spawn_local(future); },
                    );
                    let io = tokio::task::spawn_local(io);
                    let (read, mut write) = tokio::io::split(agent);
                    let mut read = BufReader::new(read).lines();
                        let connection = Rc::new(connection);
                        let caller = connection.clone();
                        let history = tokio::task::spawn_local(async move {
                            fetch_sessions(&caller, "/workspace".into()).await
                        });
                    for page in 0..2 {
                        let line = read.next_line().await.unwrap().unwrap();
                        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                        assert_eq!(request["method"], "session/list");
                        assert_eq!(request["params"]["cwd"], "/workspace");
                        assert_eq!(request["params"]["cursor"], if page == 0 { serde_json::Value::Null } else { serde_json::json!("next") });
                        let mut result = serde_json::json!({"sessions":[{"sessionId":"first","cwd":"/workspace"}]});
                        if page == 1 {
                            result["sessions"].as_array_mut().unwrap().push(serde_json::json!({"sessionId":"second","cwd":"/workspace"}));
                        }
                        if page == 0 || cyclic { result["nextCursor"] = serde_json::json!("next"); }
                        let response = serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result});
                        write.write_all((response.to_string()+"\n").as_bytes()).await.unwrap();
                    }
                        let result = history.await.unwrap();
                    if cyclic {
                        assert!(result.unwrap_err().contains("repeated page cursor"));
                    } else {
                        let ids: Vec<_> = result.unwrap().iter().map(|info| info.session_id.to_string()).collect();
                        assert_eq!(ids, ["first", "second"]);
                    }
                    assert!(session.borrow().id.is_none());
                    io.abort();
                    let _ = io.await;
                }
            }).await.expect("history wire stalled");
        }).await;
    }

    #[tokio::test]
    async fn an_unanswered_history_list_does_not_block_the_next_prompt() {
        const AGENT: &str = r#"
pending=
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) reply "$id" '{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"list":{}}}}' ;;
    *'"method":"session/new"'*) reply "$id" '{"sessionId":"old"}' ;;
    *'"method":"session/list"'*)
      pending=$id
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"old","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"listing started"}}}}' ;;
    *'"method":"session/prompt"'*)
      reply "$id" '{"stopReason":"end_turn"}'
      reply "$pending" '{"sessions":[]}' ;;
  esac
done
"#;
        tokio::task::LocalSet::new()
            .run_until(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let (commands, incoming) = mpsc::channel(16);
                    let (events, mut updates) = mpsc::channel(16);
                    let launch = Launch {
                        program: "/bin/sh".into(),
                        args: vec!["-c".into(), AGENT.into()],
                        workspace: std::env::temp_dir(),
                        initial_prompt: None,
                        resume_session: None,
                    };
                    let worker = tokio::task::spawn_local(run(launch, incoming, events));
                    assert!(matches!(
                        updates.recv().await.unwrap(),
                        Event::Ready {
                            list_sessions: true,
                            ..
                        }
                    ));
                    commands.send(Command::ListSessions(7)).await.unwrap();
                    assert!(matches!(updates.recv().await.unwrap(), Event::Update(_)));
                    commands
                        .send(Command::Prompt("after closing the picker".into()))
                        .await
                        .unwrap();
                    let mut finished = false;
                    let mut listed = false;
                    while !finished || !listed {
                        match updates.recv().await.unwrap() {
                            Event::Finished(Ok(_)) => finished = true,
                            Event::Sessions {
                                request: 7,
                                result: Ok(sessions),
                            } => {
                                assert!(sessions.is_empty());
                                listed = true;
                            }
                            _ => panic!("unexpected event while listing"),
                        }
                    }
                    commands.send(Command::Shutdown).await.unwrap();
                    worker.await.unwrap();
                })
                .await
                .expect("history listing blocked the prompt");
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp::Client as _;
    use tokio::io::AsyncWriteExt;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    fn request(id: &str) -> acp::RequestPermissionRequest {
        acp::RequestPermissionRequest::new(
            "session",
            acp::ToolCallUpdate::new(
                id.to_owned(),
                acp::ToolCallUpdateFields::new().title("测试命令"),
            ),
            vec![
                acp::PermissionOption::new(
                    "once",
                    "允许这一次",
                    acp::PermissionOptionKind::AllowOnce,
                ),
                acp::PermissionOption::new(
                    "deny",
                    "拒绝这一次",
                    acp::PermissionOptionKind::RejectOnce,
                ),
            ],
        )
    }

    fn active_session() -> Rc<RefCell<Session>> {
        let session = Rc::new(RefCell::new(Session::new()));
        session.borrow_mut().id = Some("session".into());
        session.borrow_mut().active = true;
        session.borrow_mut().changing = false;
        session
    }

    #[tokio::test(flavor = "current_thread")]
    async fn permission_choices_and_cancellation_round_trip_over_acp_wire() {
        tokio::task::LocalSet::new().run_until(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                let session = active_session();
                let (events, mut updates) = mpsc::channel(4);
                let (transport, agent) = tokio::io::duplex(16384);
                let (incoming, outgoing) = tokio::io::split(transport);
                let (connection, io) = acp::ClientSideConnection::new(
                    Client { session: session.clone(), events }, outgoing.compat_write(), incoming.compat(), |future| { tokio::task::spawn_local(future); });
                let io = tokio::task::spawn_local(io);
                let (read, mut write) = tokio::io::split(agent);
                let mut read = BufReader::new(read);
                for (id, choice) in [(1, Some(0)), (2, Some(1)), (3, None)] {
                    let mut message = serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":request(&id.to_string())})).unwrap();
                    message.push(b'\n');
                    write.write_all(&message).await.unwrap();
                    let Event::Permission(mut permission) = updates.recv().await.unwrap() else { panic!("expected permission"); };
                    if let Some(choice) = choice { assert!(permission.choose(choice).is_some()); }
                    else { session.borrow_mut().end_turn(); }
                    let mut line = String::new();
                    read.read_line(&mut line).await.unwrap();
                    let response: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(response["id"], id);
                    let expected = match choice {
                        Some(0) => serde_json::json!({"outcome":"selected","optionId":"once"}),
                        Some(_) => serde_json::json!({"outcome":"selected","optionId":"deny"}),
                        None => serde_json::json!({"outcome":"cancelled"}),
                    };
                    assert_eq!(response["result"]["outcome"], expected);
                    if choice.is_none() { assert!(permission.is_closed()); }
                }
                drop(connection);
                io.abort();
                let _ = io.await;
            }).await.expect("ACP permission round trip stalled");
        }).await;
    }

    #[tokio::test]
    async fn invalid_or_out_of_turn_permissions_are_cancelled_without_display() {
        let session = active_session();
        let (events, mut updates) = mpsc::channel(4);
        let client = Client {
            session: session.clone(),
            events,
        };
        let mut invalid = vec![];
        let mut foreign = request("foreign");
        foreign.session_id = "other-session".into();
        invalid.push(foreign);
        let mut empty = request("empty");
        empty.options.clear();
        invalid.push(empty);
        let mut duplicate = request("duplicate");
        duplicate.options.push(duplicate.options[0].clone());
        invalid.push(duplicate);
        let mut blank = request("blank");
        blank.options[0].name = "\x1b\n".into();
        invalid.push(blank);
        for request in invalid {
            assert_eq!(
                client.request_permission(request).await.unwrap().outcome,
                acp::RequestPermissionOutcome::Cancelled
            );
        }
        session.borrow_mut().end_turn();
        assert_eq!(
            client
                .request_permission(request("late"))
                .await
                .unwrap()
                .outcome,
            acp::RequestPermissionOutcome::Cancelled
        );
        assert!(updates.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_closed_permission_is_reported_from_the_wire() {
        const AGENT: &str = r#"
turn=
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
closed() { printf '{"jsonrpc":"2.0","method":"_mindcode/permission_closed","params":{"sessionId":"%s","requestId":"%s"}}\n' "$1" "$2"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"id":"ask"'*) reply "$turn" '{"stopReason":"end_turn"}' ;;
    *'"method":"initialize"'*) reply "$id" '{"protocolVersion":1,"agentCapabilities":{}}' ;;
    *'"method":"session/new"'*) reply "$id" '{"sessionId":"old"}' ;;
    *'"method":"session/prompt"'*)
      turn=$id
      printf '%s\n' '{"jsonrpc":"2.0","id":"ask","method":"session/request_permission","params":{"sessionId":"old","toolCall":{"toolCallId":"call","title":"write a.txt"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}],"_meta":{"mindcode":{"requestId":"perm-1"}}}}'
      closed other perm-2
      closed old perm-1 ;;
  esac
done
"#;
        tokio::task::LocalSet::new()
            .run_until(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let (commands, incoming) = mpsc::channel(16);
                    let (events, mut updates) = mpsc::channel(16);
                    let launch = Launch {
                        program: "/bin/sh".into(),
                        args: vec!["-c".into(), AGENT.into()],
                        workspace: std::env::temp_dir(),
                        initial_prompt: None,
                        resume_session: None,
                    };
                    let worker = tokio::task::spawn_local(run(launch, incoming, events));
                    assert!(matches!(updates.recv().await.unwrap(), Event::Ready { .. }));
                    commands.send(Command::Prompt("go".into())).await.unwrap();
                    // The two travel different ways and may arrive in either order.
                    let (mut asked, mut closed) = (None, None);
                    while asked.is_none() || closed.is_none() {
                        match updates.recv().await.unwrap() {
                            Event::Permission(permission) => asked = Some(permission),
                            Event::PermissionClosed(request) => {
                                assert!(closed.replace(request).is_none());
                            }
                            _ => panic!("unexpected event before the turn ends"),
                        }
                    }
                    assert_eq!(closed.as_deref(), Some("perm-1"));
                    assert_eq!(asked.unwrap().request_id.as_deref(), Some("perm-1"));
                    // Closing the panel answers the request, and the turn ends.
                    assert!(matches!(
                        updates.recv().await.unwrap(),
                        Event::Finished(Ok(_))
                    ));
                    commands.send(Command::Shutdown).await.unwrap();
                    worker.await.unwrap();
                })
                .await
                .expect("the closed permission never arrived");
            })
            .await;
    }

    #[test]
    fn a_closed_permission_is_named_only_for_the_session_on_screen() {
        let session = active_session();
        let closed = |params| session.borrow().permission_closed(&params);
        assert_eq!(
            closed(serde_json::json!({"sessionId":"session","requestId":"perm-1"})).as_deref(),
            Some("perm-1")
        );
        assert_eq!(
            closed(serde_json::json!({"sessionId":"other","requestId":"perm-1"})),
            None
        );
        assert_eq!(closed(serde_json::json!({"sessionId":"session"})), None);
    }

    #[tokio::test]
    async fn cancellation_releases_queued_and_backpressured_permissions() {
        let session = active_session();
        let (events, mut updates) = mpsc::channel(1);
        let client = Client {
            session: session.clone(),
            events,
        };
        let first = client.request_permission(request("one"));
        let second = client.request_permission(request("two"));
        tokio::pin!(first, second);
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        session.borrow_mut().end_turn();
        // Starting another turn must not revive a previous request.
        session.borrow_mut().active = true;
        let (one, two) = tokio::join!(first, second);
        for response in [one, two] {
            assert_eq!(
                response.unwrap().outcome,
                acp::RequestPermissionOutcome::Cancelled
            );
        }
        let Event::Permission(permission) = updates.recv().await.unwrap() else {
            panic!("permission expected");
        };
        assert!(permission.is_closed());
        assert!(updates.try_recv().is_err());
    }

    #[tokio::test]
    async fn session_switch_keeps_early_command_updates_after_ready() {
        let session = RefCell::new(Session::new());
        let notification = |id: &str, name: &str| {
            acp::SessionNotification::new(
                id.to_owned(),
                acp::SessionUpdate::AvailableCommandsUpdate(acp::AvailableCommandsUpdate::new(
                    vec![acp::AvailableCommand::new(name, "description")],
                )),
            )
        };
        assert!(session
            .borrow_mut()
            .notification(notification("new", "stale"))
            .is_none());
        assert!(session
            .borrow_mut()
            .notification(notification("new", "review"))
            .is_none());
        assert!(session
            .borrow_mut()
            .notification(notification("wrong", "wrong"))
            .is_none());
        assert!(session
            .borrow_mut()
            .notification(acp::SessionNotification::new(
                "new",
                acp::SessionUpdate::UsageUpdate(acp::UsageUpdate::new(12_345, 262_144)),
            ))
            .is_none());
        let (events, mut updates) = mpsc::channel(4);
        let id = activate_session(acp::NewSessionResponse::new("new"), &session, &events)
            .await
            .unwrap();
        assert_eq!(id.to_string(), "new");
        assert!(matches!(updates.recv().await.unwrap(), Event::Ready { id, .. } if id == "new"));
        let Event::Update(update) = updates.recv().await.unwrap() else {
            panic!("commands expected");
        };
        let acp::SessionUpdate::AvailableCommandsUpdate(commands) = update.update else {
            panic!();
        };
        assert_eq!(commands.available_commands[0].name, "review");
        let Event::Update(update) = updates.recv().await.unwrap() else {
            panic!("usage expected");
        };
        assert!(
            matches!(update.update, acp::SessionUpdate::UsageUpdate(usage)
            if usage.used == 12_345 && usage.size == 262_144)
        );
        assert!(updates.try_recv().is_err());
        assert!(session
            .borrow_mut()
            .notification(notification("wrong", "ignored"))
            .is_none());
        assert!(session.borrow().deferred.is_empty());
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::*;
    use acp::Client as _;
    use tokio::io::AsyncWriteExt;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    fn active() -> Rc<RefCell<Session>> {
        let mut session = Session::new();
        session.id = Some("session".into());
        session.active = true;
        session.changing = false;
        session.interactions = true;
        session.run = Some(RunIdentity {
            task_id: "task".into(),
            run_number: 1,
        });
        Rc::new(RefCell::new(session))
    }

    fn question(id: &str) -> serde_json::Value {
        serde_json::json!({"sessionId":"session","taskId":"task","runNumber":1,"requestId":id,"question":"验证范围？"})
    }

    fn request(params: serde_json::Value) -> acp::ExtRequest {
        acp::ExtRequest::new(
            "mindcode/ask_user",
            serde_json::value::to_raw_value(&params).unwrap().into(),
        )
    }

    fn value(response: acp::ExtResponse) -> serde_json::Value {
        serde_json::from_str(response.0.get()).unwrap()
    }

    #[tokio::test]
    async fn question_wire_responses_preserve_identity_and_cancel_expired_requests() {
        tokio::task::LocalSet::new().run_until(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                let session = active();
                let (events, mut updates) = mpsc::channel(4);
                let (transport, agent) = tokio::io::duplex(16384);
                let (incoming, outgoing) = tokio::io::split(transport);
                let (connection, io) = acp::ClientSideConnection::new(Client { session: session.clone(), events }, outgoing.compat_write(), incoming.compat(), |future| { tokio::task::spawn_local(future); });
                let io = tokio::task::spawn_local(io);
                let (read, mut write) = tokio::io::split(agent);
                let mut read = BufReader::new(read);
                for (id, answer) in [(1, Some("仅验证当前组件\n保留草稿")), (2, Some("当前组件\n\n补充说明")), (3, None)] {
                    let mut params = question(&id.to_string());
                    if id == 2 {
                        params["options"] = serde_json::json!([{"label":"当前组件","description":"只运行相关测试"}]);
                    }
                    let mut message = serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":id,"method":"_mindcode/ask_user","params":params})).unwrap();
                    message.push(b'\n');
                    write.write_all(&message).await.unwrap();
                    let Event::Question(mut question) = updates.recv().await.unwrap() else { panic!("question event"); };
                    assert_eq!(question.run, session.borrow().run.clone().unwrap());
                    if let Some(answer) = answer {
                        if id == 2 {
                            assert_eq!(question.options[0].label, "当前组件");
                            assert_eq!(question.options[0].description, "只运行相关测试");
                            question.editor.set_text("补充说明");
                        } else {
                            assert!(question.options.is_empty());
                            question.editor.set_text(answer);
                        }
                        assert!(question.answer());
                    } else {
                        assert_eq!(session.borrow_mut().run_notification(&serde_json::json!({"sessionId":"session","taskId":null})), Some(None));
                    }
                    let mut line = String::new();
                    read.read_line(&mut line).await.unwrap();
                    let response: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(response["id"], id);
                    assert_eq!(response["result"], answer.map_or_else(|| serde_json::json!({"cancelled":true}), |answer| serde_json::json!({"answer":answer})));
                    if answer.is_none() { assert!(question.is_closed()); }
                }
                drop(connection);
                io.abort();
                let _ = io.await;
            }).await.expect("question wire stalled");
        }).await;
    }

    #[tokio::test]
    async fn invalid_questions_and_duplicate_request_ids_never_reach_the_ui() {
        let session = active();
        let (events, mut updates) = mpsc::channel(1);
        let client = Client {
            session: session.clone(),
            events,
        };
        for (field, invalid) in [
            ("sessionId", serde_json::json!("foreign")),
            ("taskId", serde_json::json!("old-task")),
            ("runNumber", serde_json::json!(2)),
            ("runNumber", serde_json::json!(0)),
            ("requestId", serde_json::json!("")),
            ("question", serde_json::json!(" \u{1b}\n")),
            ("question", serde_json::json!("x".repeat(64 * 1024 + 1))),
            (
                "options",
                serde_json::json!([{"label":"ok","description":false}]),
            ),
        ] {
            let mut params = question("invalid");
            params[field] = invalid;
            assert_eq!(
                value(client.ext_method(request(params)).await.unwrap()),
                serde_json::json!({"cancelled":true})
            );
        }
        session.borrow_mut().interactions = false;
        assert_eq!(
            value(
                client
                    .ext_method(request(question("unsupported")))
                    .await
                    .unwrap()
            ),
            serde_json::json!({"cancelled":true})
        );
        session.borrow_mut().interactions = true;
        assert!(updates.try_recv().is_err());
        let first = client.ext_method(request(question("same-id")));
        tokio::pin!(first);
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(
            value(
                client
                    .ext_method(request(question("same-id")))
                    .await
                    .unwrap()
            ),
            serde_json::json!({"cancelled":true})
        );
        let Event::Question(question) = updates.recv().await.unwrap() else {
            panic!("question");
        };
        drop(question);
        assert_eq!(
            value(first.await.unwrap()),
            serde_json::json!({"cancelled":true})
        );
        assert!(updates.try_recv().is_err());
    }

    #[tokio::test]
    async fn run_end_releases_visible_and_backpressured_questions_without_reviving_them() {
        let session = active();
        let (events, mut updates) = mpsc::channel(1);
        let client = Client {
            session: session.clone(),
            events,
        };
        let first = client.ext_method(request(question("one")));
        let second = client.ext_method(request(question("two")));
        tokio::pin!(first, second);
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        assert!(session
            .borrow_mut()
            .run_notification(&serde_json::json!({"sessionId":"wrong","taskId":null}))
            .is_none());
        assert!(session
            .borrow_mut()
            .run_notification(
                &serde_json::json!({"sessionId":"session","taskId":"task","runNumber":0})
            )
            .is_none());
        assert!(futures::poll!(&mut first).is_pending());
        session
            .borrow_mut()
            .run_notification(&serde_json::json!({"sessionId":"session","taskId":null}));
        session.borrow_mut().run_notification(
            &serde_json::json!({"sessionId":"session","taskId":"task","runNumber":2}),
        );
        let (one, two) = tokio::join!(first, second);
        for response in [one, two] {
            assert_eq!(
                value(response.unwrap()),
                serde_json::json!({"cancelled":true})
            );
        }
        let Event::Question(question) = updates.recv().await.unwrap() else {
            panic!("question");
        };
        assert!(question.is_closed());
        assert!(updates.try_recv().is_err());
    }

    #[tokio::test]
    async fn steering_wire_ack_wins_after_run_end_and_silent_peer_requires_disconnect() {
        tokio::task::LocalSet::new().run_until(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let session = active();
                let (events, _updates) = mpsc::channel(4);
                let (transport, agent) = tokio::io::duplex(16384);
                let (incoming, outgoing) = tokio::io::split(transport);
                let (connection, io) = acp::ClientSideConnection::new(Client { session: session.clone(), events }, outgoing.compat_write(), incoming.compat(), |future| { tokio::task::spawn_local(future); });
                let io = tokio::task::spawn_local(io);
                let (read, mut write) = tokio::io::split(agent);
                let mut read = BufReader::new(read);
                let run = session.borrow().run.clone().unwrap();
                for (reply_body, success) in [(Some(serde_json::json!({"queued":true})), true), (Some(serde_json::json!({"queued":false})), false), (None, false)] {
                    let (ended, receive) = watch::channel(0);
                    let input_id = "queued-input";
                    let steer = send_steering(&connection, "session".into(), run.clone(), "先验证取消".into(), input_id.into(), receive);
                    tokio::pin!(steer);
                    let mut line = String::new();
                    tokio::select! {
                        _ = &mut steer => panic!("steering completed without request"),
                        result = read.read_line(&mut line) => { result.unwrap(); },
                    }
                    let message: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(message["method"], "_mindcode/steer");
                    assert_eq!(message["params"], serde_json::json!({"sessionId":"session","taskId":"task","runNumber":1,"text":"先验证取消","inputId":input_id}));
                    ended.send(1).unwrap();
                    assert!(futures::poll!(&mut steer).is_pending());
                    if let Some(body) = &reply_body {
                        let mut response = serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":message["id"],"result":body})).unwrap();
                        response.push(b'\n');
                        write.write_all(&response).await.unwrap();
                    }
                    let reply = steer.await;
                    assert_eq!(reply.result.is_ok(), success);
                    assert_eq!(reply.close_connection, reply_body.is_none());
                    assert_eq!(reply.id, input_id);
                }
                drop(connection);
                io.abort();
                let _ = io.await;
            }).await.expect("steering wire stalled");
        }).await;
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn user(id: &str, text: &str) -> acp::SessionNotification {
        acp::SessionNotification::new(
            id.to_owned(),
            acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(text.into())),
        )
    }

    fn old_session() -> Rc<RefCell<Session>> {
        let mut session = Session::new();
        session.id = Some("old".into());
        session.changing = false;
        session.load_session = true;
        Rc::new(RefCell::new(session))
    }

    #[tokio::test]
    async fn replay_is_staged_for_the_target_and_activated_as_one_complete_event() {
        for target in ["old", "saved"] {
            let session = old_session();
            session.borrow_mut().begin_load(target.into());
            for notification in [
                user(target, "first"),
                user("foreign", "ignored"),
                user(target, "second"),
            ] {
                assert!(session.borrow_mut().notification(notification).is_none());
            }
            assert_eq!(session.borrow().id.as_ref().unwrap().to_string(), "old");
            let (events, mut updates) = mpsc::channel(1);
            let id = activate_session(acp::NewSessionResponse::new(target), &session, &events)
                .await
                .unwrap();
            let Event::Ready {
                id: activated,
                restored,
                load_session,
                history,
                ..
            } = updates.recv().await.unwrap()
            else {
                panic!("atomic activation expected");
            };
            assert_eq!(id.to_string(), target);
            assert_eq!(activated, target);
            assert!(restored && load_session);
            assert_eq!(history, vec![user(target, "first"), user(target, "second")]);
            assert!(updates.try_recv().is_err());
            assert!(session.borrow().loading.is_none());
        }
    }

    #[tokio::test]
    async fn failed_or_oversized_replay_never_replaces_the_current_session() {
        let session = old_session();
        session.borrow_mut().begin_load("saved".into());
        session
            .borrow_mut()
            .notification(user("saved", "partial history"));
        session.borrow_mut().abort_change();
        assert_eq!(session.borrow().id.as_ref().unwrap().to_string(), "old");
        assert!(session
            .borrow_mut()
            .notification(user("saved", "late"))
            .is_none());
        for byte_limit in [true, false] {
            session.borrow_mut().begin_load("saved".into());
            {
                let mut state = session.borrow_mut();
                let loading = state.loading.as_mut().unwrap();
                if byte_limit {
                    loading.bytes = MAX_REPLAY_BYTES;
                } else {
                    loading.history = vec![user("saved", ""); MAX_REPLAY_UPDATES];
                }
            }
            session.borrow_mut().notification(user("saved", "overflow"));
            let (events, mut updates) = mpsc::channel(1);
            assert!(
                activate_session(acp::NewSessionResponse::new("saved"), &session, &events)
                    .await
                    .is_err()
            );
            assert!(updates.try_recv().is_err());
            assert_eq!(session.borrow().id.as_ref().unwrap().to_string(), "old");
            assert!(!session.borrow().changing);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn load_wire_history_precedes_activation_and_error_discards_partial_replay() {
        tokio::task::LocalSet::new().run_until(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                for fail in [false, true] {
                    let session = old_session();
                    session.borrow_mut().begin_load("saved".into());
                    let (events, mut updates) = mpsc::channel(4);
                    let (transport, agent) = tokio::io::duplex(32768);
                    let (incoming, outgoing) = tokio::io::split(transport);
                    let staged = session.clone();
                    let incoming = futures::stream::unfold(BufReader::new(incoming), move |mut reader| {
                        let staged = staged.clone();
                        async move {
                            let mut frame = Vec::new();
                            if reader.read_until(b'\n', &mut frame).await.unwrap() == 0 { return None; }
                            let message: serde_json::Value = serde_json::from_slice(&frame).unwrap();
                            if message["method"] == "session/update" {
                                let notification = serde_json::from_value(message["params"].clone()).unwrap();
                                assert!(staged.borrow_mut().notification(notification).is_none());
                            }
                            Some((Ok::<_, std::io::Error>(frame), reader))
                        }
                    }).boxed_local().into_async_read();
                    let (connection, io) = acp::ClientSideConnection::new(
                        Client { session: session.clone(), events: events.clone() }, outgoing.compat_write(), incoming,
                        |future| { tokio::task::spawn_local(future); },
                    );
                    let io = tokio::task::spawn_local(io);
                    let (read, mut write) = tokio::io::split(agent);
                    let mut read = BufReader::new(read);
                    let load = load_session(&connection, "saved".into(), "/workspace".into());
                    tokio::pin!(load);
                    assert!(futures::poll!(&mut load).is_pending());
                    let mut line = String::new();
                    read.read_line(&mut line).await.unwrap();
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["method"], "session/load");
                    assert_eq!(request["params"]["sessionId"], "saved");
                    assert_eq!(request["params"]["cwd"], "/workspace");
                    let replay = user("saved", "saved message");
                    let frame = serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":replay}).to_string() + "\n";
                    write.write_all(frame.as_bytes()).await.unwrap();
                    while session.borrow().loading.as_ref().unwrap().history.is_empty() { tokio::task::yield_now().await; }
                    assert!(updates.try_recv().is_err(), "history must not be exposed before the load response");
                    let reply = if fail {
                        serde_json::json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32603,"message":"load failed"}})
                    } else {
                        serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"_meta":{"mindcode":{"model":"restored-model"}},"configOptions":[{"id":"permissions","name":"权限","type":"select","currentValue":"ask_user","options":[{"value":"ask_user","name":"逐次审批"}]}]}})
                    };
                    write.write_all((reply.to_string() + "\n").as_bytes()).await.unwrap();
                    match load.await {
                        Ok(response) => {
                            assert!(!fail);
                            activate_session(response, &session, &events).await.unwrap();
                            let Event::Ready { restored, history, model, config_options, .. } = updates.recv().await.unwrap() else { panic!("ready expected"); };
                            assert!(restored);
                            assert_eq!(model, "restored-model");
                            assert_eq!(history, vec![replay]);
                            assert_eq!(config_options.len(), 1);
                            assert_eq!(config_options[0].id.to_string(), "permissions");
                        }
                        Err(LoadError::Failed(_)) => {
                            assert!(fail);
                            session.borrow_mut().abort_change();
                            assert_eq!(session.borrow().id.as_ref().unwrap().to_string(), "old");
                            assert!(updates.try_recv().is_err());
                        }
                        Err(LoadError::Unknown) => panic!("wire response was timely"),
                    }
                    io.abort();
                    let _ = io.await;
                }
            }).await.unwrap();
        }).await;
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    #[tokio::test(flavor = "current_thread")]
    async fn setting_wire_success_rejection_and_unconfirmed_result_remain_distinct() {
        tokio::task::LocalSet::new().run_until(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                for outcome in ["success", "rejected", "unconfirmed"] {
                    let (events, _) = mpsc::channel(4);
                    let session = Rc::new(RefCell::new(Session::new()));
                    let (transport, peer) = tokio::io::duplex(16384);
                    let (incoming, outgoing) = tokio::io::split(transport);
                    let (connection, io) = acp::ClientSideConnection::new(
                        Client { session, events }, outgoing.compat_write(), incoming.compat(),
                        |future| { tokio::task::spawn_local(future); },
                    );
                    let io = tokio::task::spawn_local(io);
                    let (read, mut write) = tokio::io::split(peer);
                    let mut read = BufReader::new(read);
                    let change = send_setting(&connection, "session".into(), "permissions".into(), "full_accept".into(), "/permissions full_accept".into());
                    tokio::pin!(change);
                    assert!(futures::poll!(&mut change).is_pending());
                    let mut line = String::new();
                    read.read_line(&mut line).await.unwrap();
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["method"], "session/set_config_option");
                    assert_eq!(request["params"]["sessionId"], "session");
                    assert_eq!(request["params"]["configId"], "permissions");
                    assert_eq!(request["params"]["value"], "full_accept");
                    let response = if outcome == "rejected" {
                        serde_json::json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32602,"message":"read-only"}})
                    } else {
                        let current = if outcome == "success" { "full_accept" } else { "ask_user" };
                        serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"configOptions":[{"id":"permissions","name":"权限","type":"select","currentValue":current,"options":[{"value":"ask_user","name":"逐次审批"},{"value":"full_accept","name":"自动允许"}]}]}})
                    };
                    write.write_all((response.to_string() + "\n").as_bytes()).await.unwrap();
                    let reply = change.await;
                    assert_eq!(reply.draft, "/permissions full_accept");
                    assert_eq!(reply.result.is_ok(), outcome == "success");
                    assert_eq!(reply.unknown, outcome == "unconfirmed");
                    io.abort();
                    let _ = io.await;
                }
            }).await.unwrap();
        }).await;
    }
}

#[cfg(test)]
mod queued_input_tests {
    use super::*;

    const BACKGROUND_AGENT: &str = r#"
mode=$1
number=0
follow=
released=0
answered=0
follow_count=0
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
automatic() { printf '%s\n' '{"jsonrpc":"2.0","method":"_mindcode/run","params":{"sessionId":"session","taskId":"task","runNumber":2,"automatic":true}}'; }
finish() {
  if [ -n "$follow" ] && [ "$released" -eq 1 ] && [ "$answered" -eq 1 ]; then
    reply "$follow" '{"stopReason":"end_turn"}'
    follow=
  fi
}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) reply "$id" '{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"list":{}}},"_meta":{"mindcode":{"interactions":1}}}' ;;
    *'"method":"session/new"'*) reply "$id" '{"sessionId":"session"}' ;;
    *'"method":"session/prompt"'*)
      number=$((number + 1))
      if [ "$number" -eq 1 ]; then
        if [ "$mode" = stale-response ]; then automatic; fi
        reply "$id" '{"stopReason":"end_turn"}'
        automatic
        automatic
      else reply "$id" '{"stopReason":"end_turn"}'; fi ;;
    *'"method":"_mindcode/follow"'*)
      follow_count=$((follow_count + 1))
      [ "$follow_count" -eq 1 ] || exit 7
      follow=$id
      printf '%s\n' '{"jsonrpc":"2.0","id":"background-question","method":"_mindcode/ask_user","params":{"sessionId":"session","taskId":"task","runNumber":2,"requestId":"q","question":"continue background work?"}}'
      finish ;;
    *'"id":"background-question"'*)
      case "$line" in *'"answer":"yes"'*) answered=1;; *) exit 8;; esac
      finish ;;
    *'"method":"session/list"'*) reply "$id" '{"sessions":[]}'; released=1; finish ;;
  esac
done
"#;

    #[tokio::test]
    async fn background_turns_ignore_stale_replies_and_keep_questions_and_queued_input() {
        tokio::task::LocalSet::new()
            .run_until(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    for mode in ["idle", "stale-response"] {
                        let (commands, incoming) = mpsc::channel(16);
                        let (events, mut updates) = mpsc::channel(64);
                        let worker = tokio::task::spawn_local(run(
                            Launch {
                                program: "/bin/sh".into(),
                                args: vec![
                                    "-c".into(),
                                    BACKGROUND_AGENT.into(),
                                    "background-agent".into(),
                                    mode.into(),
                                ],
                                workspace: std::env::temp_dir(),
                                initial_prompt: None,
                                resume_session: None,
                            },
                            incoming,
                            events,
                        ));
                        assert!(matches!(updates.recv().await.unwrap(), Event::Ready { .. }));
                        commands
                            .send(Command::Prompt("start".into()))
                            .await
                            .unwrap();
                        while !matches!(updates.recv().await.unwrap(), Event::BackgroundStarted) {}
                        commands
                            .send(Command::Enqueue {
                                id: "next".into(),
                                text: "independent work".into(),
                            })
                            .await
                            .unwrap();
                        let mut questions = 0;
                        loop {
                            match updates.recv().await.unwrap() {
                                Event::Enqueued(_) => break,
                                Event::Question(mut question) => {
                                    question.editor.set_text("yes");
                                    assert!(question.answer());
                                    questions += 1;
                                }
                                Event::BackgroundStarted
                                | Event::Finished(_)
                                | Event::QueuedStarted { .. } => {
                                    panic!("background turn was duplicated or ended early")
                                }
                                Event::Disconnected(error) => panic!("{error}"),
                                _ => {}
                            }
                        }
                        commands.send(Command::ListSessions(1)).await.unwrap();
                        let mut finished = 0;
                        let mut started = 0;
                        while finished < 2 {
                            match updates.recv().await.unwrap() {
                                Event::Question(mut question) => {
                                    question.editor.set_text("yes");
                                    assert!(question.answer());
                                    questions += 1;
                                }
                                Event::Finished(result) => {
                                    assert!(result.is_ok(), "{result:?}");
                                    finished += 1;
                                }
                                Event::QueuedStarted { id, .. } => {
                                    assert_eq!(finished, 1);
                                    assert_eq!(id, "next");
                                    started += 1;
                                }
                                Event::BackgroundStarted => panic!("duplicate background turn"),
                                Event::Disconnected(error) => panic!("{error}"),
                                _ => {}
                            }
                        }
                        assert_eq!((questions, started), (1, 1));
                        commands.send(Command::Shutdown).await.unwrap();
                        worker.await.unwrap();
                    }
                })
                .await
                .expect("background turn protocol stalled");
            })
            .await;
    }

    const AGENT: &str = r#"
mode=$1
number=0
pending=
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
notify() { printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) reply "$id" '{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"list":{}}},"_meta":{"mindcode":{"interactions":1}}}' ;;
    *'"method":"session/new"'*) reply "$id" '{"sessionId":"session"}' ;;
    *'"method":"session/prompt"'*)
      number=$((number + 1))
      if [ "$number" -eq 1 ]; then
        pending=$id
        printf '%s\n' '{"jsonrpc":"2.0","method":"_mindcode/run","params":{"sessionId":"session","taskId":"task","runNumber":1}}'
        notify first-running
      else
        notify "ran-$number"
        reply "$id" '{"stopReason":"end_turn"}'
      fi ;;
    *'"method":"_mindcode/steer"'*) notify promotion-received; reply "$id" '{"queued":false}' ;;
    *'"method":"session/list"'*)
      reply "$id" '{"sessions":[]}'
      if [ "$mode" = failed-turn ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"failed first turn"}}\n' "$pending"
      else
        reply "$pending" '{"stopReason":"end_turn"}'
      fi ;;
  esac
done
"#;

    #[tokio::test]
    async fn queue_runs_fifo_pauses_after_failure_and_keeps_rejected_promotions() {
        tokio::task::LocalSet::new()
            .run_until(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    for mode in ["normal", "failed-turn", "rejected-promotion"] {
                        let (commands, incoming) = mpsc::channel(16);
                        let (events, mut updates) = mpsc::channel(64);
                        let launch = Launch {
                            program: "/bin/sh".into(),
                            args: vec![
                                "-c".into(),
                                AGENT.into(),
                                "queue-agent".into(),
                                mode.into(),
                            ],
                            workspace: std::env::temp_dir(),
                            initial_prompt: None,
                            resume_session: None,
                        };
                        let worker = tokio::task::spawn_local(run(launch, incoming, events));
                        assert!(matches!(updates.recv().await.unwrap(), Event::Ready { .. }));
                        commands
                            .send(Command::Prompt("first".into()))
                            .await
                            .unwrap();
                        while !matches!(updates.recv().await.unwrap(), Event::Update(_)) {}
                        for name in ["second", "third"] {
                            commands
                                .send(Command::Enqueue {
                                    id: name.into(),
                                    text: name.into(),
                                })
                                .await
                                .unwrap();
                            loop {
                                match updates.recv().await.unwrap() {
                                    Event::Enqueued(id) => {
                                        assert_eq!(id, name);
                                        break;
                                    }
                                    Event::QueuedStarted { .. } => {
                                        panic!("queued input ran before first finished")
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if mode == "rejected-promotion" {
                            commands
                                .send(Command::SendNow("third".into()))
                                .await
                                .unwrap();
                            let mut noticed = false;
                            let mut rejected = false;
                            while !noticed || !rejected {
                                match updates.recv().await.unwrap() {
                                    Event::Update(_) => noticed = true,
                                    Event::Steered { id, result } => {
                                        assert_eq!(id, "third");
                                        assert!(result.is_err());
                                        rejected = true;
                                    }
                                    Event::QueuedStarted { .. } => {
                                        panic!("rejected promotion started a prompt")
                                    }
                                    _ => {}
                                }
                            }
                        }
                        commands.send(Command::ListSessions(7)).await.unwrap();
                        let mut started = Vec::new();
                        let mut finished = 0;
                        if mode == "failed-turn" {
                            loop {
                                match updates.recv().await.unwrap() {
                                    Event::Finished(result) => {
                                        assert!(result.is_err());
                                        break;
                                    }
                                    Event::QueuedStarted { .. } => {
                                        panic!("queued input ran before failure")
                                    }
                                    _ => {}
                                }
                            }
                            commands
                                .send(Command::Enqueue {
                                    id: "fourth".into(),
                                    text: "fourth".into(),
                                })
                                .await
                                .unwrap();
                            loop {
                                match updates.recv().await.unwrap() {
                                    Event::Enqueued(id) => {
                                        assert_eq!(id, "fourth");
                                        break;
                                    }
                                    Event::QueuedStarted { .. } => {
                                        panic!("failed turn did not pause the queue")
                                    }
                                    _ => {}
                                }
                            }
                            commands.send(Command::ResumeQueue).await.unwrap();
                        }
                        while finished < 3 {
                            match updates.recv().await.unwrap() {
                                Event::QueuedStarted { id, text } => {
                                    assert_eq!(id, text);
                                    started.push(id);
                                }
                                Event::Finished(result) => {
                                    assert!(result.is_ok());
                                    finished += 1;
                                }
                                Event::QueueError { error, .. } => panic!("{error}"),
                                _ => {}
                            }
                        }
                        if mode == "failed-turn" {
                            assert_eq!(started, ["second", "third", "fourth"]);
                        } else {
                            assert_eq!(started, ["second", "third"]);
                        }
                        commands.send(Command::Shutdown).await.unwrap();
                        worker.await.unwrap();
                    }
                })
                .await
                .expect("queued input protocol stalled");
            })
            .await;
    }
}

#[cfg(test)]
mod compaction_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_terminal_notice_stops_compaction_cancellation_before_the_rpc_reply() {
        let mut session = Session::new();
        session.id = Some("s".into());
        session.compaction_supported = true;
        session.compaction_pending = true;
        let notice = |state| json!({"sessionId":"s","id":"a","trigger":"manual","state":state,"beforeTokens":1000,"afterTokens":100,"estimated":true});
        assert!(session.compaction_cancellable());
        assert!(session
            .compaction_notification(&notice("started"))
            .is_some());
        assert!(session.compaction_cancellable());
        assert!(session
            .compaction_notification(&notice("finished"))
            .is_some());
        assert!(session.compacting());
        assert!(!session.compaction_cancellable());
    }

    #[tokio::test]
    async fn activation_uses_the_owner_capability_and_restores_the_latest_status() {
        let (events, mut updates) = mpsc::channel(16);
        let session = Rc::new(RefCell::new(Session::new()));
        let started = json!({"id":"c","trigger":"automatic","state":"started","beforeTokens":1000,"estimated":true});
        for enabled in [true, false] {
            let mut response = acp::NewSessionResponse::new("s");
            if enabled {
                response = response.meta(
                    json!({"mindcode":{"compaction":1,"compactionStatus":started}})
                        .as_object()
                        .unwrap()
                        .clone(),
                );
            }
            activate_session(response, &session, &events).await.unwrap();
            match updates.recv().await.unwrap() {
                Event::Ready {
                    compaction_supported,
                    compaction,
                    ..
                } => {
                    assert_eq!(compaction_supported, enabled);
                    assert_eq!(compaction.is_some(), enabled);
                    assert_eq!(session.borrow().compacting(), enabled);
                }
                _ => panic!("expected activation"),
            }
        }
    }

    #[tokio::test]
    async fn activation_does_not_replay_older_compactions_over_the_owner_snapshot() {
        for completed_after_snapshot in [false, true] {
            let (events, mut updates) = mpsc::channel(16);
            let session = Rc::new(RefCell::new(Session::new()));
            session.borrow_mut().changing = true;
            let status = |id, state, revision| json!({"sessionId":"s", "id":id,"trigger":"manual","state":state,"beforeTokens":1000,"afterTokens":100,"estimated":true,"revision":revision});
            for value in [
                status("a", "started", 1),
                status("a", "finished", 2),
                status("b", "started", 3),
            ] {
                assert!(session
                    .borrow_mut()
                    .compaction_notification(&value)
                    .is_none());
            }
            if completed_after_snapshot {
                session
                    .borrow_mut()
                    .compaction_notification(&status("b", "finished", 5));
            }
            let response = acp::NewSessionResponse::new("s").meta(
                json!({"mindcode":{"compaction":1,"compactionStatus":status("b", "started", 4)}})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            activate_session(response, &session, &events).await.unwrap();
            match updates.recv().await.unwrap() {
                Event::Ready {
                    compaction: Some(status),
                    ..
                } => {
                    assert_eq!(status.id, "b");
                    assert_eq!(status.active(), !completed_after_snapshot);
                }
                _ => panic!("expected current operation in activation"),
            }
        }
    }

    #[tokio::test]
    async fn a_pending_compaction_can_be_cancelled_without_releasing_queued_input() {
        const AGENT: &str = r#"
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
notice() { printf '{"jsonrpc":"2.0","method":"_mindcode/compaction","params":{"sessionId":"s","id":"c","trigger":"manual","state":"%s","beforeTokens":1000,"estimated":true}}\n' "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) reply "$id" '{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"list":{}}}}' ;;
    *'"method":"session/new"'*) reply "$id" '{"sessionId":"s","_meta":{"mindcode":{"compaction":1}}}' ;;
    *'"method":"_mindcode/compact"'*) pending=$id; notice started ;;
    *'"method":"session/cancel"'*) notice cancelled; printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"cancelled"}}\n' "$pending" ;;
    *'"method":"session/list"'*) reply "$id" '{"sessions":[]}' ;;
    *'"method":"session/prompt"'*) reply "$id" '{"stopReason":"end_turn"}' ;;
  esac
done
"#;
        tokio::task::LocalSet::new().run_until(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let (commands, incoming) = mpsc::channel(16);
                let (events, mut updates) = mpsc::channel(32);
                let launch = Launch { program:"/bin/sh".into(), args:vec!["-c".into(), AGENT.into()], workspace:std::env::temp_dir(), initial_prompt:None, resume_session:None };
                let worker = tokio::task::spawn_local(run(launch, incoming, events));
                assert!(matches!(updates.recv().await.unwrap(), Event::Ready { compaction_supported:true, .. }));
                commands.send(Command::Compact).await.unwrap();
                assert!(matches!(updates.recv().await.unwrap(), Event::Compaction(status) if status.active()));
                commands.send(Command::Enqueue { id:"queued".into(), text:"next".into() }).await.unwrap();
                assert!(matches!(updates.recv().await.unwrap(), Event::Enqueued(_)));
                commands.send(Command::Cancel).await.unwrap();
                let mut cancelled = false;
                let mut replied = false;
                while !cancelled || !replied {
                    match updates.recv().await.unwrap() {
                        Event::Compaction(status) => { assert_eq!(status.state, crate::compaction::State::Cancelled); cancelled = true; }
                        Event::Compacted(Err(_)) => replied = true,
                        Event::QueuedStarted { .. } => panic!("compaction released queued input"),
                        _ => panic!("unexpected compaction event"),
                    }
                }
                commands.send(Command::ListSessions(7)).await.unwrap();
                assert!(matches!(updates.recv().await.unwrap(), Event::Sessions { request:7, .. }));
                commands.send(Command::ResumeQueue).await.unwrap();
                assert!(matches!(updates.recv().await.unwrap(), Event::QueuedStarted { id, .. } if id == "queued"));
                assert!(matches!(updates.recv().await.unwrap(), Event::Finished(Ok(_))));
                commands.send(Command::Shutdown).await.unwrap();
                worker.await.unwrap();
            }).await.expect("compaction blocked cancellation or queue handling");
        }).await;
    }
}

#[cfg(test)]
mod login_tests {
    use super::*;
    use crate::login::{Operation, Request};

    const AGENT: &str = r#"
mode=$1
selected=0
created=0
waiting=
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
options='[{"id":"model","name":"Model","type":"select","currentValue":"openai/model-a","options":[{"value":"openai/model-a","name":"Model A"}]}]'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) reply "$id" '{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"_meta":{"mindcode":{"auth":1}}}' ;;
    *'"action":"status"'*)
      if [ "$mode" = existing ]; then reply "$id" '{"ready":true}'; else reply "$id" '{"ready":false}'; fi ;;
    *'"action":"methods"'*) reply "$id" '{"providers":[]}' ;;
    *'"action":"api_key"'*) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"Rejected sk-sensitive-fixture"}}\n' "$id" ;;
    *'"action":"select"'*) selected=1; reply "$id" '{}' ;;
    *'"action":"oauth_wait"'*) waiting=$id ;;
    *'"action":"cancel"'*) reply "$id" '{}'; if [ -n "$waiting" ]; then reply "$waiting" '{}'; waiting=; fi ;;
    *'"method":"session/new"'*)
      [ "$mode" != resume ] || exit 7
      [ "$created" = 0 ] || exit 8
      if [ "$mode" != existing ]; then [ "$selected" = 1 ] || exit 9; fi
      created=1; reply "$id" '{"sessionId":"s1"}' ;;
    *'"method":"session/load"'*)
      [ "$selected" = 1 ] || exit 10
      case "$mode" in
        resume) reply "$id" '{}' ;;
        resume-timeout) printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"saved","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"partial history"}}}}' ;;
        *) exit 10 ;;
      esac ;;
    *'"method":"session/set_config_option"'*)
      [ "$mode" = existing ] && [ "$selected" = 1 ] || exit 11
      reply "$id" "{\"configOptions\":$options}" ;;
    *'"method":"session/prompt"'*)
      [ "$selected" = 1 ] || exit 12
      reply "$id" '{"stopReason":"end_turn"}' ;;
  esac
done
"#;

    #[tokio::test]
    async fn login_creates_or_restores_only_after_selection_and_keeps_existing_sessions() {
        tokio::task::LocalSet::new().run_until(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                for mode in ["setup", "resume", "existing"] {
                    let (commands, incoming) = mpsc::channel(16);
                    let (events, mut updates) = mpsc::channel(32);
                    let worker = tokio::task::spawn_local(run(Launch {
                        program: "/bin/sh".into(), args: vec!["-c".into(), AGENT.into(), "login-agent".into(), mode.into()],
                        workspace: std::env::temp_dir(), initial_prompt: None,
                        resume_session: (mode == "resume").then(|| "saved".into()),
                    }, incoming, events));
                    assert!(matches!(updates.recv().await, Some(Event::LoginSupported(true))));
                    if mode == "existing" {
                        assert!(matches!(updates.recv().await, Some(Event::Ready { id, .. }) if id == "s1"));
                    } else {
                        assert!(matches!(updates.recv().await, Some(Event::AwaitingLogin)));
                    }
                    commands.send(Command::Login(Request { id: 1, operation: Operation::Select { provider: "openai".into(), model: "model-a".into() } })).await.unwrap();
                    if mode == "existing" {
                        assert!(matches!(updates.recv().await, Some(Event::LoginConfigured(options)) if options.len() == 1));
                    } else {
                        assert!(matches!(updates.recv().await, Some(Event::Ready { restored, id, .. }) if restored == (mode == "resume") && id == if restored {"saved"} else {"s1"}));
                    }
                    assert!(matches!(updates.recv().await, Some(Event::Login { request: 1, result: Ok(_) })));
                    commands.send(Command::Prompt("after login".into())).await.unwrap();
                    assert!(matches!(updates.recv().await, Some(Event::Finished(Ok(_)))));
                    commands.send(Command::Shutdown).await.unwrap();
                    worker.await.unwrap();
                }
            }).await.expect("login did not finish");
        }).await;
    }

    #[tokio::test]
    async fn login_restore_timeout_closes_the_connection_before_retrying() {
        tokio::task::LocalSet::new()
            .run_until(async {
                tokio::time::timeout(Duration::from_secs(20), async {
                    let (commands, incoming) = mpsc::channel(16);
                    let (events, mut updates) = mpsc::channel(32);
                    let worker = tokio::task::spawn_local(run(
                        Launch {
                            program: "/bin/sh".into(),
                            args: vec![
                                "-c".into(),
                                AGENT.into(),
                                "login-agent".into(),
                                "resume-timeout".into(),
                            ],
                            workspace: std::env::temp_dir(),
                            initial_prompt: None,
                            resume_session: Some("saved".into()),
                        },
                        incoming,
                        events,
                    ));
                    assert!(matches!(
                        updates.recv().await,
                        Some(Event::LoginSupported(true))
                    ));
                    assert!(matches!(updates.recv().await, Some(Event::AwaitingLogin)));
                    let select = Request {
                        id: 1,
                        operation: Operation::Select {
                            provider: "openai".into(),
                            model: "model-a".into(),
                        },
                    };
                    commands.send(Command::Login(select.clone())).await.unwrap();
                    assert!(matches!(
                        updates.recv().await,
                        Some(Event::Disconnected(error)) if error.contains("unknown")
                    ));
                    worker.await.unwrap();
                    assert!(commands.send(Command::Login(select)).await.is_err());
                    assert!(updates.recv().await.is_none());
                })
                .await
                .expect("login restore did not close after timing out");
            })
            .await;
    }

    #[tokio::test]
    async fn oauth_wait_can_be_cancelled_and_reflected_keys_are_redacted() {
        tokio::task::LocalSet::new()
            .run_until(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    let (commands, incoming) = mpsc::channel(16);
                    let (events, mut updates) = mpsc::channel(32);
                    let worker = tokio::task::spawn_local(run(
                        Launch {
                            program: "/bin/sh".into(),
                            args: vec![
                                "-c".into(),
                                AGENT.into(),
                                "login-agent".into(),
                                "setup".into(),
                            ],
                            workspace: std::env::temp_dir(),
                            initial_prompt: None,
                            resume_session: None,
                        },
                        incoming,
                        events,
                    ));
                    assert!(matches!(
                        updates.recv().await,
                        Some(Event::LoginSupported(true))
                    ));
                    assert!(matches!(updates.recv().await, Some(Event::AwaitingLogin)));
                    commands
                        .send(Command::Login(Request {
                            id: 1,
                            operation: Operation::Wait {
                                attempt: "attempt".into(),
                            },
                        }))
                        .await
                        .unwrap();
                    commands
                        .send(Command::Login(Request {
                            id: 2,
                            operation: Operation::Cancel {
                                attempt: Some("attempt".into()),
                            },
                        }))
                        .await
                        .unwrap();
                    assert!(matches!(
                        updates.recv().await,
                        Some(Event::Login {
                            request: 2,
                            result: Ok(_)
                        })
                    ));
                    commands
                        .send(Command::Login(Request {
                            id: 3,
                            operation: Operation::ApiKey {
                                provider: "openai".into(),
                                key: "sk-sensitive-fixture".into(),
                            },
                        }))
                        .await
                        .unwrap();
                    let Some(Event::Login {
                        request: 3,
                        result: Err(error),
                    }) = updates.recv().await
                    else {
                        panic!("safe error expected");
                    };
                    assert!(!error.contains("sk-sensitive-fixture"));
                    assert!(error.contains("[redacted]"));
                    commands.send(Command::Shutdown).await.unwrap();
                    worker.await.unwrap();
                })
                .await
                .expect("login cancellation blocked");
            })
            .await;
    }
}
