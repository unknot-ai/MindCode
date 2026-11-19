//! A session owner driven over its socket by real ACP clients, with a
//! scripted model in place of a provider.

use agent_client_protocol::{self as acp, Agent as _};
use async_trait::async_trait;
use mindcode_acp::{ext, socket_path};
use mindcode_config::Paths;
use mindcode_core::{ControlKind, Message, Role, ToolCall};
use mindcode_provider::{
    ErrorKind, ModelRequest, ModelResponse, Provider, ProviderError, TextSink,
};
use mindcode_server::{serve, Options};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::sync::Semaphore;
use tokio::task::{spawn_local, JoinHandle, LocalSet};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

enum Turn {
    Text(&'static str),
    SummaryAfter(Arc<Semaphore>, &'static str),
    IncompleteSummary(&'static str),
    ContextOverflow,
    NetworkError,
    Call(&'static str, Value),
    CallAfter(Arc<Semaphore>, &'static str, Value),
    Hang,
}

/// What to answer a request with, given its number and its messages.
type Script = Box<dyn Fn(usize, &[Message]) -> Turn + Send + Sync>;

/// An in-context summary request repeats the tools of the decision requests;
/// a standalone one offers none.
fn assert_summary_tools(request: &ModelRequest<'_>) {
    let standalone = request.messages.len() == 2
        && request.messages[0].content.starts_with(include_str!(
            "../../mindcode-provider/prompts/compact-standalone.md"
        ));
    assert_eq!(request.tools.is_empty(), standalone);
}

struct Model {
    script: Script,
    requests: Mutex<Vec<(String, Vec<Message>)>>,
    /// The tools offered with each request.
    tools: Mutex<Vec<Vec<String>>>,
    /// The session each request was made for.
    session_ids: Mutex<Vec<Option<String>>>,
    /// Every request waits for a permit when set.
    gate: Option<Arc<Semaphore>>,
}

#[async_trait]
impl Provider for Model {
    async fn complete(
        &self,
        request: ModelRequest<'_>,
        _: TextSink<'_>,
    ) -> Result<ModelResponse, ProviderError> {
        let index = {
            let mut requests = self.requests.lock().unwrap();
            requests.push((request.model.to_string(), request.messages.to_vec()));
            let tools = request.tools.iter().map(|t| t.name.clone()).collect();
            self.tools.lock().unwrap().push(tools);
            self.session_ids
                .lock()
                .unwrap()
                .push(request.session_id.map(str::to_owned));
            requests.len() - 1
        };
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        let mut response = ModelResponse::default();
        match (self.script)(index, request.messages) {
            Turn::Hang => std::future::pending().await,
            Turn::Text(text) => response.content = text.into(),
            Turn::SummaryAfter(gate, text) => {
                assert_summary_tools(&request);
                gate.acquire().await.unwrap().forget();
                response.content = text.into();
                response.finish_reason = Some("stop".into());
            }
            Turn::IncompleteSummary(text) => {
                assert_summary_tools(&request);
                response.content = text.into();
                response.finish_reason = Some("length".into());
            }
            Turn::NetworkError => {
                let mut error = ProviderError::transport("network unavailable");
                error.retryable = false;
                return Err(error);
            }
            Turn::ContextOverflow => {
                assert_summary_tools(&request);
                return Err(ProviderError {
                    kind: ErrorKind::ContextLengthExceeded,
                    status: Some(400),
                    message: "synthetic context window exceeded".into(),
                    retryable: false,
                    retry_after: None,
                });
            }
            Turn::Call(name, arguments) => response.tool_calls.push(ToolCall {
                id: format!("call{index}"),
                name: name.into(),
                arguments,
            }),
            Turn::CallAfter(gate, name, arguments) => {
                gate.acquire().await.unwrap().forget();
                response.tool_calls.push(ToolCall {
                    id: format!("call{index}"),
                    name: name.into(),
                    arguments,
                });
            }
        }
        Ok(response)
    }
}

fn write(name: &str) -> Turn {
    Turn::Call("write", json!({"path": name, "content": "written"}))
}

/// What a client was sent, and how it reacts.
#[derive(Default)]
struct Seen {
    updates: RefCell<Vec<Value>>,
    usage: RefCell<Vec<Value>>,
    runs: RefCell<Vec<Value>>,
    compactions: RefCell<Vec<Value>>,
    permissions: RefCell<Vec<Value>>,
    /// The permission prompts that were taken back, by request ID.
    closed: RefCell<Vec<String>>,
    questions: RefCell<Vec<Value>>,
    /// The option picked in permission prompts; none are answered without one.
    decision: Cell<Option<&'static str>>,
    /// Permission prompts are answered only once this has a permit.
    hold: RefCell<Option<Rc<Semaphore>>>,
    answers: RefCell<VecDeque<&'static str>>,
}

impl Seen {
    fn kinds(&self) -> Vec<String> {
        let updates = self.updates.borrow();
        updates
            .iter()
            .map(|update| update["sessionUpdate"].as_str().unwrap().to_string())
            .collect()
    }

    fn said(&self, kind: &str) -> String {
        let updates = self.updates.borrow();
        updates
            .iter()
            .filter(|update| update["sessionUpdate"] == kind)
            .map(|update| update["content"]["text"].as_str().unwrap())
            .collect()
    }
}

struct Recorder(Rc<Seen>);

#[async_trait(?Send)]
impl acp::Client for Recorder {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        self.0
            .permissions
            .borrow_mut()
            .push(serde_json::to_value(&args).unwrap());
        let hold = self.0.hold.borrow().clone();
        if let Some(hold) = hold {
            hold.acquire().await.unwrap().forget();
        }
        Ok(acp::RequestPermissionResponse::new(
            match self.0.decision.get() {
                Some(option) => acp::RequestPermissionOutcome::Selected(
                    acp::SelectedPermissionOutcome::new(option),
                ),
                None => acp::RequestPermissionOutcome::Cancelled,
            },
        ))
    }

    async fn session_notification(&self, args: acp::SessionNotification) -> acp::Result<()> {
        let updates = if matches!(&args.update, acp::SessionUpdate::UsageUpdate(_)) {
            &self.0.usage
        } else {
            &self.0.updates
        };
        updates
            .borrow_mut()
            .push(serde_json::to_value(&args.update).unwrap());
        Ok(())
    }

    async fn ext_method(&self, args: acp::ExtRequest) -> acp::Result<acp::ExtResponse> {
        assert_eq!(args.method.as_ref(), ext::ASK_USER);
        self.0
            .questions
            .borrow_mut()
            .push(serde_json::from_str(args.params.get()).unwrap());
        let reply = match self.0.answers.borrow_mut().pop_front() {
            Some(answer) => json!({"answer": answer}),
            None => json!({"cancelled": true}),
        };
        Ok(acp::ExtResponse::new(
            serde_json::value::to_raw_value(&reply).unwrap().into(),
        ))
    }

    async fn ext_notification(&self, args: acp::ExtNotification) -> acp::Result<()> {
        let params: Value = serde_json::from_str(args.params.get()).unwrap();
        match args.method.as_ref() {
            ext::RUN => self.0.runs.borrow_mut().push(params),
            ext::COMPACTION => self.0.compactions.borrow_mut().push(params),
            ext::PERMISSION_CLOSED => {
                let request = params["requestId"].as_str().unwrap().to_string();
                self.0.closed.borrow_mut().push(request);
            }
            other => panic!("unexpected notification {other}"),
        }
        Ok(())
    }
}

struct Client {
    conn: Rc<acp::ClientSideConnection>,
    seen: Rc<Seen>,
    io: JoinHandle<()>,
    session: String,
}

impl Client {
    async fn open(
        read: impl AsyncRead + Unpin + 'static,
        write: impl AsyncWrite + Unpin + 'static,
        interactive: bool,
        question_options: bool,
    ) -> Self {
        let seen = Rc::new(Seen::default());
        let (conn, io) = acp::ClientSideConnection::new(
            Recorder(seen.clone()),
            write.compat_write(),
            read.compat(),
            |future| {
                spawn_local(future);
            },
        );
        let io = spawn_local(async move {
            let _ = io.await;
        });
        let mut hello = acp::InitializeRequest::new(acp::ProtocolVersion::V1);
        if interactive {
            let mut meta = json!({"mindcode": {"interactions": 1}});
            if question_options {
                meta["mindcode"]["questionOptions"] = json!(1);
            }
            hello = hello.meta(meta.as_object().unwrap().clone());
        }
        let welcome = conn.initialize(hello).await.unwrap();
        assert!(welcome.agent_capabilities.load_session);
        Self {
            conn: Rc::new(conn),
            seen,
            io,
            session: String::new(),
        }
    }

    async fn create(&mut self, workspace: &Path) -> acp::NewSessionResponse {
        let response = self
            .conn
            .new_session(acp::NewSessionRequest::new(workspace))
            .await
            .unwrap();
        self.session = response.session_id.to_string();
        response
    }

    async fn load(
        &mut self,
        session: &str,
        workspace: &Path,
    ) -> acp::Result<acp::LoadSessionResponse> {
        self.session = session.to_string();
        self.conn
            .load_session(acp::LoadSessionRequest::new(session.to_string(), workspace))
            .await
    }

    fn prompt(&self, text: &str) -> impl Future<Output = acp::Result<acp::PromptResponse>> {
        let conn = self.conn.clone();
        let request = acp::PromptRequest::new(self.session.clone(), vec![text.into()]);
        async move { conn.prompt(request).await }
    }

    async fn turn(&self, text: &str) -> acp::StopReason {
        within(self.prompt(text)).await.unwrap().stop_reason
    }

    async fn ext(&self, method: &str, params: Value) -> acp::Result<Value> {
        let params = serde_json::value::to_raw_value(&params).unwrap();
        let response = self
            .conn
            .ext_method(acp::ExtRequest::new(method, params.into()))
            .await?;
        Ok(serde_json::from_str(response.0.get()).unwrap())
    }

    async fn set(&self, option: &str, value: &str) -> acp::Result<Value> {
        let request = acp::SetSessionConfigOptionRequest::new(
            self.session.clone(),
            option.to_string(),
            value.to_string(),
        );
        let response = self.conn.set_session_config_option(request).await?;
        Ok(serde_json::to_value(response.config_options).unwrap())
    }

    /// Waits until everything said so far in `kind` chunks reads `expected`.
    async fn says(&self, kind: &str, expected: &str) {
        for _ in 0..600 {
            if self.seen.said(kind) == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "expected {expected:?} in {kind}, saw {:?} and runs {:?}",
            self.seen.updates.borrow(),
            self.seen.runs.borrow()
        );
    }

    /// Waits until the Runs announced so far are numbered `expected`.
    async fn ran(&self, expected: &[u64]) {
        let numbers = || -> Vec<u64> {
            let runs = self.seen.runs.borrow();
            runs.iter()
                .map(|run| run["runNumber"].as_u64().unwrap())
                .collect()
        };
        for _ in 0..600 {
            if numbers() == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("expected runs {expected:?}, saw {:?}", numbers());
    }

    fn close(self) {
        self.io.abort();
    }
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), future)
        .await
        .expect("timed out")
}

/// Handlers of notifications run after the response that follows them.
async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..600 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never happened: {what}");
}

struct World {
    root: PathBuf,
    paths: Paths,
    workspace: PathBuf,
    model: Arc<Model>,
}

impl World {
    fn new(
        approval: &str,
        gate: Option<Arc<Semaphore>>,
        script: impl Fn(usize) -> Turn + Send + Sync + 'static,
    ) -> Self {
        Self::scripted(approval, gate, move |index, _| script(index))
    }

    fn scripted(
        approval: &str,
        gate: Option<Arc<Semaphore>>,
        script: impl Fn(usize, &[Message]) -> Turn + Send + Sync + 'static,
    ) -> Self {
        // Socket paths are short; the system temp dir may not be.
        let root = PathBuf::from("/tmp").join(mindcode_core::new_id("mc"));
        let paths = Paths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
        };
        let workspace = root.join("workspace");
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let models = json!({"providers": {"fake": {
            "protocol": "openai-chat",
            "base_url": "http://localhost",
            "models": [{"id": "m1", "name": "Model One"}, {"id": "m2"}],
        }}});
        fs::write(paths.config_dir.join("models.json"), models.to_string()).unwrap();
        let auth = json!({"fake": {"key": "secret"}});
        fs::write(paths.config_dir.join("auth.json"), auth.to_string()).unwrap();
        let config = format!("approval_mode = \"{approval}\"\n");
        fs::write(paths.config_dir.join("config.toml"), config).unwrap();
        fs::write(
            paths.config_dir.join("settings.toml"),
            "[skills]\ndirectories = []\n",
        )
        .unwrap();
        Self {
            root,
            paths,
            workspace: workspace.canonicalize().unwrap(),
            model: Arc::new(Model {
                script: Box::new(script),
                requests: Mutex::default(),
                tools: Mutex::default(),
                session_ids: Mutex::default(),
                gate,
            }),
        }
    }

    fn options(&self, session: &str) -> Options {
        let model = self.model.clone();
        Options {
            vacant: Duration::from_millis(200),
            providers: Arc::new(move |_, _| Ok(model.clone())),
            ..Options::new(self.paths.clone(), session, &self.workspace)
        }
    }

    fn start(&self, session: &str) -> JoinHandle<Result<(), String>> {
        spawn_local(serve(self.options(session)))
    }

    fn socket(&self, session: &str) -> PathBuf {
        socket_path(&self.paths.run(), session)
    }

    async fn stream(&self, session: &str) -> UnixStream {
        for _ in 0..2000 {
            if let Ok(stream) = UnixStream::connect(self.socket(session)).await {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the owner of {session} never listened");
    }

    /// Starts an owner the way the launcher does and connects to it.
    async fn open(&self, session: &str, resume: bool) -> Result<UnixStream, String> {
        let options = Options {
            resume,
            ..self.options(session)
        };
        let owner = spawn_local(serve(options));
        loop {
            if let Ok(stream) = UnixStream::connect(self.socket(session)).await {
                return Ok(stream);
            }
            if owner.is_finished() {
                return Err(owner.await.unwrap().expect_err("the owner left quietly"));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn connect(&self, session: &str, interactive: bool) -> Client {
        let (read, write) = self.stream(session).await.into_split();
        Client::open(read, write, interactive, false).await
    }

    fn request(&self, index: usize) -> (String, Vec<Message>) {
        self.model.requests.lock().unwrap()[index].clone()
    }

    fn file(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.workspace.join(name)).ok()
    }

    /// The tools offered with the latest request.
    fn tools(&self) -> Vec<String> {
        self.model.tools.lock().unwrap().last().unwrap().clone()
    }

    /// The diagnostic log of a session.
    fn log(&self, session: &str) -> String {
        fs::read_dir(self.paths.logs())
            .unwrap()
            .map(|day| {
                fs::read_to_string(day.unwrap().path().join(format!("{session}.log"))).unwrap()
            })
            .collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn option<'a>(options: &'a Value, id: &str) -> &'a Value {
    let options = options.as_array().unwrap();
    options.iter().find(|option| option["id"] == id).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn command_output_arrives_before_completion_on_the_original_card() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call(
            "command",
            json!({
                "command":"printf 'FIRST\\n'; while [ ! -f progress ]; do sleep 0.02; done; printf 'MIDDLE\\n'; while [ ! -f release ]; do sleep 0.02; done; printf 'LAST\\n'",
                "yield_time_ms":1, "process_timeout_ms":10000, "mode":"completion",
            }),
        ),
        _ => Turn::Text("Done."),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            let turn = spawn_local(client.prompt("run the command"));
            eventually("live output before command exits", || {
                client
                    .seen
                    .updates
                    .borrow()
                    .iter()
                    .any(|u| u["rawOutput"]["output"] == "FIRST\n" && u["status"] == "in_progress")
            })
            .await;
            assert!(!turn.is_finished());
            assert_eq!(world.model.requests.lock().unwrap().len(), 1);
            fs::write(world.workspace.join("progress"), "").unwrap();
            eventually("later output without another model request", || {
                client.seen.updates.borrow().iter().any(|u| {
                    u["toolCallId"] == "call0"
                        && u["rawOutput"]["output"] == "FIRST\nMIDDLE\n"
                        && u["status"] == "in_progress"
                })
            })
            .await;
            assert!(!turn.is_finished());
            assert_eq!(world.model.requests.lock().unwrap().len(), 1);
            fs::write(world.workspace.join("release"), "").unwrap();
            assert_eq!(
                within(turn).await.unwrap().unwrap().stop_reason,
                acp::StopReason::EndTurn
            );
            eventually("final output on original command", || {
                client.seen.updates.borrow().iter().any(|u| {
                    u["toolCallId"] == "call0"
                        && u["rawOutput"]["output"] == "FIRST\nMIDDLE\nLAST\n"
                        && u["status"] == "completed"
                })
            })
            .await;
            assert_eq!(
                client
                    .seen
                    .kinds()
                    .iter()
                    .filter(|kind| *kind == "tool_call")
                    .count(),
                1
            );
            assert_eq!(world.model.requests.lock().unwrap().len(), 2);
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn process_output_can_be_read_in_read_only_mode_without_sending_input() {
    let world = World::scripted("full_accept", None, |index, messages| match index {
        0 => Turn::Call(
            "command",
            json!({
                "command":"if IFS= read -r line; then printf 'RECEIVED:%s\\n' \"$line\"; else printf 'EOF\\n'; fi",
                "mode":"session", "yield_time_ms":10, "process_timeout_ms":3000,
            }),
        ),
        2 | 4 => {
            let id = messages
                .iter()
                .filter(|m| m.role == Role::Tool)
                .find_map(|m| {
                    let body: Value = serde_json::from_str(&m.content).ok()?;
                    body["result"]["session_id"].as_str().map(str::to_string)
                })
                .unwrap();
            let mut args = json!({"session_id":id,"yield_time_ms":0});
            if index == 4 {
                args["data"] = json!("hello\n");
            }
            Turn::Call("write_stdin", args)
        }
        _ => Turn::Text("Done."),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            assert_eq!(
                client.turn("start the interactive command").await,
                acp::StopReason::EndTurn
            );
            client.set("permissions", "read_only").await.unwrap();
            assert_eq!(
                client.turn("read its output without sending input").await,
                acp::StopReason::EndTurn
            );
            let (_, messages) = world.request(3);
            let read = messages
                .iter()
                .rev()
                .find(|m| m.role == Role::Tool)
                .unwrap();
            let read: Value = serde_json::from_str(&read.content).unwrap();
            assert_eq!(read["ok"], true);
            assert_eq!(read["result"]["state"], "running");
            assert_eq!(read["result"]["output"], "");

            assert_eq!(
                client.turn("send hello followed by a newline").await,
                acp::StopReason::EndTurn
            );
            let (_, messages) = world.request(5);
            let write = messages
                .iter()
                .rev()
                .find(|m| m.role == Role::Tool)
                .unwrap();
            let write: Value = serde_json::from_str(&write.content).unwrap();
            assert_eq!(write["ok"], false);
            assert_eq!(write["error"]["reason"], "policy_denied");

            let finished = within(async {
                loop {
                    let result = client.seen.updates.borrow().iter().find_map(|update| {
                        (update["toolCallId"] == "call0"
                            && update["rawOutput"]["termination_reason"] == "process_timeout"
                            && update["rawOutput"]["state"] == "signaled")
                            .then(|| update["rawOutput"].clone())
                    });
                    if let Some(result) = result {
                        break result;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert_eq!(finished["output"], "");
            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["permissions"], "read_only");
            assert_eq!(status["task"]["status"], "COMPLETED");
            assert!(client.seen.permissions.borrow().is_empty());
            client.close();
            within(owner).await.unwrap().unwrap();
            assert_eq!(world.model.requests.lock().unwrap().len(), 6);
            let store = mindcode_session::ConversationStore::new(world.paths.conversations());
            let saved = store.load("s1").unwrap().unwrap();
            assert_eq!(
                saved
                    .rollout
                    .iter()
                    .filter(
                        |message| message.control == Some(mindcode_core::ControlKind::Inbox)
                            && message.content.contains("process_timeout")
                    )
                    .count(),
                1
            );
            assert_eq!(fs::read_dir(world.paths.run()).unwrap().count(), 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn background_processes_keep_the_owner_alive_and_persist_their_final_result() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call(
            "command",
            json!({
                "command":"printf 'READY\\n'; while [ ! -f release ]; do sleep 0.02; done; printf 'FINISHED\\n'",
                "mode":"session", "yield_time_ms":10,
            }),
        ),
        _ => Turn::Text("Done."),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            assert_eq!(
                client.turn("start in background").await,
                acp::StopReason::EndTurn
            );
            eventually("background card stays running", || {
                client
                    .seen
                    .updates
                    .borrow()
                    .iter()
                    .any(|u| u["rawOutput"]["output"] == "READY\n" && u["status"] == "in_progress")
            })
            .await;
            client.close();
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(
                !owner.is_finished(),
                "owner exited with a background process"
            );
            let mut client = world.connect("s1", true).await;
            client.load("s1", &world.workspace).await.unwrap();
            fs::write(world.workspace.join("release"), "").unwrap();
            eventually("background completion updates the original card", || {
                client.seen.updates.borrow().iter().any(|u| {
                    u["rawOutput"]["output"] == "READY\nFINISHED\n" && u["status"] == "completed"
                })
            })
            .await;
            eventually("idle agent wakes once for the final result", || {
                world.model.requests.lock().unwrap().len() == 3
            })
            .await;
            let followed = client
                .ext(ext::FOLLOW, json!({"sessionId":"s1"}))
                .await
                .unwrap();
            assert_eq!(followed["stopReason"], "end_turn");
            assert_eq!(world.model.requests.lock().unwrap().len(), 3);
            assert!(client
                .seen
                .runs
                .borrow()
                .iter()
                .any(|run| run["automatic"] == true));
            client.close();
            within(owner).await.unwrap().unwrap();

            let owner = spawn_local(serve(Options {
                resume: true,
                ..world.options("s1")
            }));
            let mut client = world.connect("s1", true).await;
            client.load("s1", &world.workspace).await.unwrap();
            eventually("completed background result replays after restart", || {
                client.seen.updates.borrow().iter().any(|u| {
                    u["sessionUpdate"] == "tool_call"
                        && u["rawOutput"]["output"] == "READY\nFINISHED\n"
                        && u["status"] == "completed"
                })
            })
            .await;
            assert_eq!(
                client.turn("check the result").await,
                acp::StopReason::EndTurn
            );
            let (_, messages) = world.request(3);
            let notices: Vec<_> = messages
                .iter()
                .filter(|m| m.control == Some(mindcode_core::ControlKind::Inbox))
                .map(|m| serde_json::from_str::<Value>(&m.content).unwrap())
                .filter(|m| m["type"] == "process_update")
                .collect();
            assert_eq!(notices.len(), 1);
            let result: Value = serde_json::from_str(notices[0]["body"].as_str().unwrap()).unwrap();
            assert_eq!(result["result"]["output"], "READY\nFINISHED\n");
            assert_eq!(world.model.requests.lock().unwrap().len(), 4);
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn background_results_wait_for_independent_work_to_reach_a_safe_step() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call(
            "command",
            json!({
                "command":"printf 'A_READY\\n'; while [ ! -f release_a ]; do sleep 0.02; done; printf 'A_DONE\\n'",
                "yield_time_ms":1, "process_timeout_ms":10000,
            }),
        ),
        1 => Turn::Call(
            "command",
            json!({
                "command":"printf 'B_WORKING\\n'; while [ ! -f release_b ]; do sleep 0.02; done; printf 'B_DONE\\n'",
                "mode":"completion", "process_timeout_ms":10000,
            }),
        ),
        _ => Turn::Text("Both finished."),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            let turn = spawn_local(client.prompt("run A and continue independent work B"));
            eventually("agent starts B while A is still running", || {
                client
                    .seen
                    .updates
                    .borrow()
                    .iter()
                    .any(|u| u["rawOutput"]["output"] == "B_WORKING\n")
            })
            .await;
            assert_eq!(world.model.requests.lock().unwrap().len(), 2);
            fs::write(world.workspace.join("release_a"), "").unwrap();
            eventually("A finishes while B is executing", || {
                client
                    .seen
                    .updates
                    .borrow()
                    .iter()
                    .any(|u| u["toolCallId"] == "call0" && u["status"] == "completed")
            })
            .await;
            assert!(!turn.is_finished());
            assert_eq!(world.model.requests.lock().unwrap().len(), 2);
            fs::write(world.workspace.join("release_b"), "").unwrap();
            assert_eq!(
                within(turn).await.unwrap().unwrap().stop_reason,
                acp::StopReason::EndTurn
            );
            let (_, messages) = world.request(2);
            assert_eq!(
                messages
                    .iter()
                    .filter(|m| m.control == Some(mindcode_core::ControlKind::Inbox)
                        && m.content.contains("process_update"))
                    .count(),
                1
            );
            assert!(messages
                .iter()
                .any(|m| m.role == Role::Tool && m.content.contains("B_DONE")));
            assert_eq!(world.model.requests.lock().unwrap().len(), 3);
            assert_eq!(client.seen.runs.borrow().len(), 1);
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_environment_is_discoverable_without_skills_and_survives_resume() {
    let world = World::scripted("read_only", None, |_, messages| {
        if messages
            .last()
            .is_some_and(|message| message.role == Role::User)
        {
            Turn::Call(
                "command",
                json!({"command": "printenv", "mode": "completion"}),
            )
        } else {
            Turn::Text("Environment read.")
        }
    });
    let environment = |messages: &[Message]| {
        let result = messages
            .iter()
            .rev()
            .find(|message| message.role == Role::Tool)
            .unwrap();
        let result: Value = serde_json::from_str(&result.content).unwrap();
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["result"]["exit_code"], 0, "{result}");
        result["result"]["output"]
            .as_str()
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once('='))
            .filter(|(name, _)| name.starts_with("MINDCODE_"))
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect::<std::collections::HashMap<_, _>>()
    };
    LocalSet::new()
        .run_until(async {
            let owner_a = world.start("identity-a");
            let owner_b = world.start("identity-b");
            let mut a = world.connect("identity-a", true).await;
            let mut b = world.connect("identity-b", true).await;
            a.create(&world.workspace).await;
            b.create(&world.workspace).await;
            let (first, second) = tokio::join!(
                a.turn("show current identity"),
                b.turn("show current identity")
            );
            assert_eq!(
                (first, second),
                (acp::StopReason::EndTurn, acp::StopReason::EndTurn)
            );
            let requests = world.model.requests.lock().unwrap().clone();
            let sessions = world.model.session_ids.lock().unwrap().clone();
            for id in ["identity-a", "identity-b"] {
                let own: Vec<_> = requests
                    .iter()
                    .zip(&sessions)
                    .filter(|(_, session)| session.as_deref() == Some(id))
                    .map(|((_, messages), _)| messages)
                    .collect();
                assert_eq!(own.len(), 2);
                assert!(!mentions(own[0], id));
                assert!(!mentions(own[0], "MINDCODE_SESSION_ID"));
                assert!(own[0]
                    .iter()
                    .all(|message| message.control != Some(ControlKind::Environment)));
                assert!(skill_updates(own[0])
                    .iter()
                    .all(|update| update["added"] == json!([])));
                let env = environment(own[1]);
                assert_eq!(env["MINDCODE_SESSION_ID"], id);
                assert_eq!(env["MINDCODE_AGENT_ID"], "main");
                assert_eq!(env["MINDCODE_WORKSPACE"], world.workspace.to_str().unwrap());
                assert_eq!(
                    env["MINDCODE_CONFIG_DIR"],
                    world.paths.config_dir.to_str().unwrap()
                );
                assert_eq!(
                    env["MINDCODE_DATA_DIR"],
                    world.paths.data_dir.to_str().unwrap()
                );
            }
            assert_eq!(world.tools().len(), 16);
            assert!(a.seen.permissions.borrow().is_empty());
            assert!(b.seen.permissions.borrow().is_empty());
            a.close();
            b.close();
            within(owner_a).await.unwrap().unwrap();
            within(owner_b).await.unwrap().unwrap();

            let owner = spawn_local(serve(Options {
                resume: true,
                ..world.options("identity-a")
            }));
            let mut resumed = world.connect("identity-a", true).await;
            resumed.load("identity-a", &world.workspace).await.unwrap();
            assert_eq!(
                resumed.turn("show current identity again").await,
                acp::StopReason::EndTurn
            );
            let requests = world.model.requests.lock().unwrap().clone();
            assert_eq!(
                environment(&requests.last().unwrap().1)["MINDCODE_SESSION_ID"],
                "identity-a"
            );
            resumed.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn child_command_environment_has_no_independent_session_address() {
    let world = World::scripted("full_accept", None, |_, messages| {
        if is_child(messages) {
            return if results(messages) == 0 {
                Turn::Call(
                    "command",
                    json!({"command": "printenv", "mode": "completion"}),
                )
            } else {
                Turn::Text("Child environment read.")
            };
        }
        if mentions(messages, "\"kind\":\"task_completed\"") {
            Turn::Text("Done.")
        } else if results(messages) == 0 {
            Turn::Call(
                "spawn_agent",
                json!({"task": "inspect environment", "name": "reader"}),
            )
        } else {
            Turn::Call("wait_agent", json!({}))
        }
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("parent-identity");
            let mut client = world.connect("parent-identity", true).await;
            client.create(&world.workspace).await;
            assert_eq!(
                client.turn("delegate environment inspection").await,
                acp::StopReason::EndTurn
            );
            let requests = world.model.requests.lock().unwrap().clone();
            let messages = requests
                .iter()
                .find(|(_, messages)| is_child(messages) && results(messages) > 0)
                .map(|(_, messages)| messages)
                .unwrap();
            let result = messages
                .iter()
                .find(|message| message.role == Role::Tool)
                .unwrap();
            let result: Value = serde_json::from_str(&result.content).unwrap();
            assert_eq!(result["result"]["exit_code"], 0, "{result}");
            let output = result["result"]["output"].as_str().unwrap();
            assert!(output.lines().any(|line| line == "MINDCODE_AGENT_ID=a1"));
            for key in [
                "MINDCODE_SESSION_ID=",
                "MINDCODE_CONFIG_DIR=",
                "MINDCODE_DATA_DIR=",
            ] {
                assert!(
                    !output.lines().any(|line| line.starts_with(key)),
                    "{output}"
                );
            }
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_runs_a_task_and_shows_it() {
    let world = World::new("full_accept", None, |index| match index {
        0 => write("a.txt"),
        _ => Turn::Text("All written."),
    });
    let instructions = format!("Use tabs.\n{}", "规".repeat(64 * 1024));
    fs::write(world.workspace.join("AGENTS.md"), instructions).unwrap();
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            let created = client.create(&world.workspace).await;
            assert_eq!(created.session_id.to_string(), "s1");
            let created = serde_json::to_value(&created).unwrap();
            assert_eq!(created["_meta"]["mindcode"]["model"], "m1");
            let model = option(&created["configOptions"], "model");
            assert_eq!(model["currentValue"], "fake/m1");
            assert_eq!(model["options"][0]["name"], "Model One");
            assert_eq!(
                model["options"][1]["_meta"]["mindcode"],
                json!({"provider": "fake", "model": "m2"})
            );
            let permissions = option(&created["configOptions"], "permissions");
            assert_eq!(permissions["currentValue"], "full_accept");

            assert_eq!(client.turn("write a file").await, acp::StopReason::EndTurn);
            assert_eq!(world.file("a.txt").as_deref(), Some("written"));
            client.says("agent_message_chunk", "All written.").await;
            // The client typed the prompt itself; it is not echoed.
            assert_eq!(
                client.seen.kinds(),
                [
                    "tool_call",
                    "tool_call_update",
                    "tool_call_update",
                    "agent_message_chunk"
                ]
            );
            let updates = client.seen.updates.borrow().clone();
            assert_eq!(
                (
                    &updates[0]["title"],
                    &updates[0]["kind"],
                    &updates[0]["toolCallId"]
                ),
                (&json!("write a.txt"), &json!("edit"), &json!("call0"))
            );
            assert_eq!(updates[1]["status"], "in_progress");
            assert_eq!(updates[2]["status"], "completed");
            let runs = client.seen.runs.borrow().clone();
            assert_eq!(runs[0]["sessionId"], "s1");
            assert_eq!(runs[0]["runNumber"], 1);

            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["task"]["status"], "COMPLETED");
            assert_eq!(status["task"]["taskId"], runs[0]["taskId"]);
            assert_eq!(
                (&status["clients"], &status["model"]),
                (&json!(1), &json!("fake/m1"))
            );
            assert_eq!(status["workspace"], world.workspace.display().to_string());

            // The system prompt leads every request; the conversation follows.
            let (model, messages) = world.request(1);
            assert_eq!(model, "m1");
            assert_eq!(messages[0].role, Role::System);
            assert!(!messages[0]
                .content
                .contains(&world.workspace.display().to_string()));
            assert!(!mentions(&messages, "Use tabs."));
            assert!(!messages[0].content.contains("<project_context>"));
            assert!(messages
                .iter()
                .all(|message| message.control != Some(ControlKind::Environment)));
            assert_eq!(messages[1].control, Some(ControlKind::Skills));
            assert_eq!(messages[2].content, "write a file");
            assert!(!messages[0].content.contains("<skills>"));
            assert!(world.tools().contains(&"skill_read".to_string()));

            // Wrong sessions and workspaces are turned away.
            let other = client
                .conn
                .prompt(acp::PromptRequest::new("s2", vec!["hi".into()]));
            assert_eq!(other.await.unwrap_err().message, "this is session s1");
            let elsewhere = client.load("s1", &world.root).await.unwrap_err();
            assert!(
                elsewhere.message.contains("belongs to workspace"),
                "{elsewhere}"
            );

            // With the last client gone the owner saves and leaves.
            client.close();
            within(owner).await.unwrap().unwrap();
            assert_eq!(fs::read_dir(world.paths.run()).unwrap().count(), 0);
            assert!(world.paths.conversations().join("s1.json").exists());
            assert_eq!(fs::read_dir(world.paths.traces()).unwrap().count(), 1);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn permissions_and_questions_reach_the_client() {
    let world = World::new("ask_user", None, |index| match index {
        0 => write("a.txt"),
        1 => Turn::Call("ask_user", json!({"question": "Which colour?"})),
        2 => Turn::Text("Blue it is."),
        3 => write("b.txt"),
        _ => Turn::Text("Left alone."),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            eventually("initial context usage", || {
                !client.seen.usage.borrow().is_empty()
            })
            .await;
            let usage = client
                .seen
                .usage
                .borrow()
                .iter()
                .find(|u| u["sessionUpdate"] == "usage_update")
                .cloned()
                .unwrap();
            assert_eq!(usage["used"], 0);
            assert_eq!(usage["size"], 262_144);
            client.seen.decision.set(Some("allow"));
            client.seen.answers.borrow_mut().push_back("blue");

            assert_eq!(client.turn("paint").await, acp::StopReason::EndTurn);
            assert_eq!(world.file("a.txt").as_deref(), Some("written"));
            let permissions = client.seen.permissions.borrow().clone();
            assert_eq!(permissions.len(), 1);
            assert_eq!(permissions[0]["toolCall"]["title"], "write a.txt");
            assert_eq!(permissions[0]["options"][0]["kind"], "allow_once");
            let questions = client.seen.questions.borrow().clone();
            assert_eq!(questions.len(), 1);
            assert_eq!(questions[0]["question"], "Which colour?");
            assert_eq!(questions[0]["runNumber"], 1);
            // The question arrives as a request, not as text on top of it.
            client.says("agent_message_chunk", "Blue it is.").await;
            let (_, messages) = world.request(2);
            assert_eq!(messages.last().unwrap().content, "blue");

            // A refusal reaches the model, which carries on.
            client.seen.decision.set(Some("reject"));
            assert_eq!(client.turn("paint more").await, acp::StopReason::EndTurn);
            assert_eq!(world.file("b.txt"), None);
            let (_, messages) = world.request(4);
            let refused = &messages.last().unwrap().content;
            assert!(refused.contains("\"ok\":false"), "{refused}");

            // Another client replays the whole conversation.
            let mut watcher = world.connect("s1", true).await;
            watcher.load("s1", &world.workspace).await.unwrap();
            eventually("the history is replayed", || {
                watcher.seen.kinds().len() == 8
            })
            .await;
            assert_eq!(
                watcher.seen.kinds(),
                [
                    "user_message_chunk",
                    "tool_call",
                    "agent_message_chunk",
                    "user_message_chunk",
                    "agent_message_chunk",
                    "user_message_chunk",
                    "tool_call",
                    "agent_message_chunk",
                ]
            );
            assert_eq!(
                watcher.seen.said("user_message_chunk"),
                "paintbluepaint more"
            );
            let replayed = watcher.seen.updates.borrow().clone();
            assert_eq!(replayed[1]["status"], "completed");
            assert_eq!(replayed[6]["status"], "failed");
            assert_eq!(replayed[2]["content"]["text"], "Which colour?");
            client.close();
            watcher.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn question_options_reach_capable_clients_and_survive_saved_history() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call(
            "ask_user",
            json!({
                "question": "Which colour?",
                "options": [
                    {"label": "Blue", "description": "Keep the existing palette."},
                    {"label": "Green"},
                ],
            }),
        ),
        _ => Turn::Text("Blue it is."),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let (read, write) = world.stream("s1").await.into_split();
            let mut client = Client::open(read, write, true, true).await;
            client.create(&world.workspace).await;
            client.seen.answers.borrow_mut().push_back("Blue");

            assert_eq!(client.turn("paint").await, acp::StopReason::EndTurn);
            let questions = client.seen.questions.borrow().clone();
            assert_eq!(questions.len(), 1);
            assert_eq!(questions[0]["question"], "Which colour?");
            assert_eq!(
                questions[0]["options"],
                json!([
                    {"label": "Blue", "description": "Keep the existing palette."},
                    {"label": "Green"},
                ])
            );
            client.says("agent_message_chunk", "Blue it is.").await;
            let formatted = "Which colour?\n\n1. Blue — Keep the existing palette.\n2. Green";
            let (_, messages) = world.request(1);
            assert!(messages
                .iter()
                .any(|message| message.role == Role::Assistant && message.content == formatted));
            assert_eq!(messages.last().unwrap(), &Message::user("Blue"));

            client.close();
            within(owner).await.unwrap().unwrap();
            let resumed = spawn_local(serve(Options {
                resume: true,
                ..world.options("s1")
            }));
            let mut replay = world.connect("s1", true).await;
            replay.load("s1", &world.workspace).await.unwrap();
            replay
                .says("agent_message_chunk", &format!("{formatted}Blue it is."))
                .await;
            replay.says("user_message_chunk", "paintBlue").await;
            assert!(replay.seen.questions.borrow().is_empty());
            replay.close();
            within(resumed).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn question_options_fall_back_to_text_for_legacy_interactive_clients() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call(
            "ask_user",
            json!({
                "question": "Which colour?",
                "options": [
                    {"label": "Blue", "description": "Keep the existing palette."},
                    {"label": "Green"},
                ],
            }),
        ),
        _ => Turn::Text("Blue it is."),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            client.seen.answers.borrow_mut().push_back("Blue");

            assert_eq!(client.turn("paint").await, acp::StopReason::EndTurn);
            let questions = client.seen.questions.borrow().clone();
            assert_eq!(questions.len(), 1);
            assert_eq!(
                questions[0]["question"],
                "Which colour?\n\n1. Blue — Keep the existing palette.\n2. Green"
            );
            assert!(questions[0].get("options").is_none());
            client.says("agent_message_chunk", "Blue it is.").await;
            assert_eq!(world.request(1).1.last().unwrap(), &Message::user("Blue"));
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn question_options_reach_plain_clients_as_text_and_accept_the_next_prompt() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call(
            "ask_user",
            json!({
                "question": "Which colour?",
                "options": [
                    {"label": "Blue", "description": "Keep the existing palette."},
                    {"label": "Green"},
                ],
            }),
        ),
        _ => Turn::Text("Green it is."),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", false).await;
            client.create(&world.workspace).await;

            assert_eq!(client.turn("paint").await, acp::StopReason::EndTurn);
            let formatted = "Which colour?\n\n1. Blue — Keep the existing palette.\n2. Green";
            client.says("agent_message_chunk", formatted).await;
            assert!(client.seen.questions.borrow().is_empty());
            assert_eq!(client.turn("Green").await, acp::StopReason::EndTurn);
            client
                .says("agent_message_chunk", &format!("{formatted}Green it is."))
                .await;
            assert_eq!(world.request(1).1.last().unwrap(), &Message::user("Green"));
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plain_client_answers_a_question_with_its_next_prompt() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call("ask_user", json!({"question": "Which colour?"})),
        _ => Turn::Text("Blue it is."),
    });
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut client = world.connect("s1", false).await;
            client.create(&world.workspace).await;

            assert_eq!(client.turn("paint").await, acp::StopReason::EndTurn);
            client.says("agent_message_chunk", "Which colour?").await;
            assert!(client.seen.questions.borrow().is_empty());
            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["task"]["status"], "WAITING_INPUT");

            assert_eq!(client.turn("blue").await, acp::StopReason::EndTurn);
            client
                .says("agent_message_chunk", "Which colour?Blue it is.")
                .await;
            let (_, messages) = world.request(1);
            assert_eq!(messages.last().unwrap().content, "blue");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_outlives_its_client_and_is_taken_over() {
    let gate = Arc::new(Semaphore::new(0));
    let world = World::new("ask_user", Some(gate.clone()), |index| match index {
        0 | 1 => write("a.txt"),
        _ => Turn::Text("Done."),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut first = world.connect("s1", true).await;
            first.create(&world.workspace).await;
            let abandoned = spawn_local(first.prompt("start"));
            // The model wants to write; a client that just leaves decides nothing.
            gate.add_permits(1);
            eventually("the client is asked", || {
                first.seen.permissions.borrow().len() == 1
            })
            .await;
            first.close();
            abandoned.abort();

            // Nobody is connected, far longer than an idle owner would stay.
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(!owner.is_finished());
            assert_eq!(world.file("a.txt"), None);

            let mut second = world.connect("s1", true).await;
            second.seen.decision.set(Some("allow"));
            second.load("s1", &world.workspace).await.unwrap();
            second.says("user_message_chunk", "start").await;
            let status = second.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["task"]["status"], "RUNNING");

            // A prompt takes the task over: it is steered, not replaced. What
            // it says does not wait behind the approval, and the write that
            // was waiting for one does not start any more.
            let turn = spawn_local(second.prompt("and say so"));
            second.ran(&[1, 2]).await;
            assert_eq!(world.file("a.txt"), None);

            // The model hears both and asks again; this client decides.
            gate.add_permits(2);
            let reason = within(turn).await.unwrap().unwrap().stop_reason;
            assert_eq!(reason, acp::StopReason::EndTurn);
            assert_eq!(world.file("a.txt").as_deref(), Some("written"));
            let (_, messages) = world.request(1);
            assert_eq!(messages.last().unwrap().content, "and say so");
            assert!(mentions(&messages, "This action did not run."));
            assert_eq!(second.seen.said("agent_message_chunk"), "Done.");

            second.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test]
async fn unfinished_tasks_survive_long_waits_and_disconnection() {
    for waiting_input in [true, false] {
        let world = World::new("full_accept", None, move |index| match index {
            0 if waiting_input => Turn::Call("ask_user", json!({"question": "Which colour?"})),
            0 => write("a.txt"),
            _ => Turn::Text("Done."),
        });
        if !waiting_input {
            fs::write(
                world.paths.config_dir.join("settings.toml"),
                "[task]\nmax_total_steps = 1\n[skills]\ndirectories = []\n",
            )
            .unwrap();
        }
        LocalSet::new()
            .run_until(async {
                let mut owner = world.start("s1");
                let mut client = world.connect("s1", false).await;
                client.create(&world.workspace).await;
                let reason = client.turn("start").await;
                assert_eq!(
                    reason,
                    if waiting_input {
                        acp::StopReason::EndTurn
                    } else {
                        acp::StopReason::MaxTurnRequests
                    }
                );
                let before = client.ext(ext::STATUS, json!({})).await.unwrap();
                assert_eq!(
                    before["task"]["status"],
                    if waiting_input {
                        "WAITING_INPUT"
                    } else {
                        "PAUSED_DECISION"
                    }
                );

                // Waiting never expires while a client is still connected.
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(31 * 60)).await;
                tokio::time::resume();
                let status = client.ext(ext::STATUS, json!({})).await.unwrap();
                assert_eq!(status["task"], before["task"]);

                client.close();
                tokio::time::sleep(Duration::from_millis(20)).await;
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(31 * 60)).await;
                tokio::time::resume();
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), &mut owner)
                        .await
                        .is_err(),
                    "an unfinished task must keep its owner"
                );

                let mut client = world.connect("s1", false).await;
                client.load("s1", &world.workspace).await.unwrap();
                let status = client.ext(ext::STATUS, json!({})).await.unwrap();
                assert_eq!(status["task"], before["task"]);
                assert_eq!(client.turn("blue").await, acp::StopReason::EndTurn);
                let status = client.ext(ext::STATUS, json!({})).await.unwrap();
                assert_eq!(status["task"]["taskId"], before["task"]["taskId"]);
                assert_eq!(status["task"]["status"], "COMPLETED");

                client.close();
                within(owner).await.unwrap().unwrap();
                assert_eq!(fs::read_dir(world.paths.run()).unwrap().count(), 0);
            })
            .await;
    }
}

#[tokio::test]
async fn an_idle_owner_stays_while_a_client_is_connected() {
    let world = World::new("full_accept", None, |_| Turn::Text("Done."));
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;

            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(31 * 60)).await;
            tokio::time::resume();
            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["clients"], 1);
            assert_eq!(status["task"], Value::Null);

            client.close();
            within(owner).await.unwrap().unwrap();
            assert_eq!(fs::read_dir(world.paths.run()).unwrap().count(), 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn model_selection_reloads_the_catalog_and_keeps_history() {
    let world = World::new("full_accept", None, |_| Turn::Text("Recorded."));
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            client.turn("Keep this conversation.").await;
            let mut spec = mindcode_config::Config::load(&world.paths.config_dir)
                .unwrap()
                .providers["fake"]
                .clone();
            spec.models.push(mindcode_config::ModelSpec {
                id: "newly-discovered".into(),
                name: "New model".into(),
                reasoning: false,
                context_window: Some(128_000),
            });
            mindcode_config::save_provider(&world.paths.config_dir, "fake", &spec).unwrap();
            let options = client.set("model", "fake/newly-discovered").await.unwrap();
            assert_eq!(
                option(&options, "model")["currentValue"],
                "fake/newly-discovered"
            );
            client.turn("Continue here.").await;
            let (model, messages) = world.request(1);
            assert_eq!(model, "newly-discovered");
            assert!(messages
                .iter()
                .any(|message| message.content == "Keep this conversation."));
            assert!(messages
                .iter()
                .any(|message| message.content == "Recorded."));
            assert!(messages
                .iter()
                .any(|message| message.content == "Continue here."));
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn login_selection_rejects_changed_credentials_before_switching() {
    let world = World::new("full_accept", None, |_| Turn::Text("Recorded."));
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            let credential = mindcode_config::Config::load(&world.paths.config_dir)
                .unwrap()
                .resolve(Some("fake"), Some("m2"))
                .unwrap()
                .credential;
            let meta = json!({"mindcode":{"login":{
                "provider":"fake", "model":"m2", "credentialId":credential.identity()
            }}});
            fs::write(
                world.paths.config_dir.join("auth.json"),
                json!({"fake":{"key":"another-account"}}).to_string(),
            )
            .unwrap();
            let request = acp::SetSessionConfigOptionRequest::new("s1", "model", "fake/m2")
                .meta(meta.as_object().unwrap().clone());
            let error = client
                .conn
                .set_session_config_option(request)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("login changed"));
            let error = client.set("model", "fake/m2").await.unwrap_err();
            assert!(error.to_string().contains("saved login changed"));
            client.turn("Use the existing selection.").await;
            assert_eq!(world.request(0).0, "m1");

            // A newly attached client must also reject stale login metadata.
            let mut other = world.connect("s1", true).await;
            let load = acp::LoadSessionRequest::new("s1", &world.workspace)
                .meta(meta.as_object().unwrap().clone());
            assert!(other.conn.load_session(load).await.is_err());
            assert!(other.seen.updates.borrow().is_empty());
            other.load("s1", &world.workspace).await.unwrap();
            other.close();
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_change_between_tasks() {
    let gate = Arc::new(Semaphore::new(8));
    let world = World::new("ask_user", Some(gate.clone()), |index| match index {
        1 => write("a.txt"),
        _ => Turn::Text("Done."),
    });
    let path = world.paths.config_dir.join("models.json");
    let mut models: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    models["providers"]["fake"]["models"][1]["context_window"] = json!(131_072);
    fs::write(path, serde_json::to_vec(&models).unwrap()).unwrap();
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            let mut watcher = world.connect("s1", true).await;
            watcher.load("s1", &world.workspace).await.unwrap();

            let options = client.set("model", "fake/m2").await.unwrap();
            assert_eq!(option(&options, "model")["currentValue"], "fake/m2");
            eventually("the other client hears of it", || {
                watcher.seen.kinds() == ["config_option_update"]
            })
            .await;
            eventually("the model's context window changes", || {
                client
                    .seen
                    .usage
                    .borrow()
                    .last()
                    .is_some_and(|usage| usage["size"] == 131_072)
                    && watcher
                        .seen
                        .usage
                        .borrow()
                        .last()
                        .is_some_and(|usage| usage["size"] == 131_072)
            })
            .await;
            client.turn("hello").await;
            assert_eq!(world.request(0).0, "m2");

            // Read-only is a one-way street, and it binds the tools.
            let options = client.set("permissions", "read_only").await.unwrap();
            let permissions = option(&options, "permissions");
            assert_eq!(permissions["currentValue"], "read_only");
            assert_eq!(permissions["options"].as_array().unwrap().len(), 1);
            client.turn("write").await;
            assert_eq!(world.file("a.txt"), None);
            assert!(client.seen.permissions.borrow().is_empty());
            let (_, messages) = world.request(1);
            assert!(messages
                .iter()
                .all(|message| message.control != Some(ControlKind::Environment)));
            let back = client.set("permissions", "ask_user").await.unwrap_err();
            assert_eq!(back.message, "a read-only session stays read-only");

            for (option, value) in [("model", "fake/m9"), ("model", "m1"), ("colour", "blue")] {
                assert!(client.set(option, value).await.is_err(), "{option}={value}");
            }

            // Not while a task is under way.
            let drained = gate
                .acquire_many(gate.available_permits() as u32)
                .await
                .unwrap();
            drained.forget();
            let turn = spawn_local(client.prompt("again"));
            eventually("the run starts", || client.seen.runs.borrow().len() == 3).await;
            let busy = client.set("model", "fake/m1").await.unwrap_err();
            assert_eq!(busy.message, "the session is busy");
            let second = watcher.prompt("me too").await.unwrap_err();
            assert_eq!(second.message, "another prompt is being answered");

            // Any process can ask about the session and cancel its task with
            // one message on a connection of its own.
            let status = world.stream("s1").await;
            let status = mindcode_acp::call(status, &ext::wire(ext::STATUS), json!({})).await;
            assert_eq!(status.unwrap()["task"]["status"], "RUNNING");
            let cancel = world.stream("s1").await;
            let params = json!({"sessionId": "s1"});
            mindcode_acp::notify(cancel, "session/cancel", params)
                .await
                .unwrap();
            let reason = within(turn).await.unwrap().unwrap().stop_reason;
            assert_eq!(reason, acp::StopReason::Cancelled);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_request_notice_survives_owner_restart() {
    let world = World::new("full_accept", None, |_| Turn::NetworkError);
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            assert!(within(client.prompt("hello")).await.is_err());
            client.close();
            within(owner).await.unwrap().unwrap();

            let owner = spawn_local(serve(Options {
                resume: true,
                ..world.options("s1")
            }));
            let mut restored = world.connect("s1", true).await;
            restored.load("s1", &world.workspace).await.unwrap();
            let updates = restored.seen.updates.borrow().clone();
            assert_eq!(updates.len(), 2);
            assert_eq!(updates[0]["content"]["text"], "hello");
            assert!(updates[1]["content"]["text"]
                .as_str()
                .unwrap()
                .contains("network unavailable"));
            assert_eq!(
                updates[1]["_meta"]["mindcode"]["kind"],
                "completion_feedback"
            );
            restored.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_resumed_by_a_new_owner() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Text("First answer."),
        _ => Turn::Text("Second answer."),
    });
    LocalSet::new()
        .run_until(async {
            let missing = Options {
                resume: true,
                ..world.options("s1")
            };
            assert_eq!(serve(missing).await.unwrap_err(), "session s1 not found");
            assert_eq!(fs::read_dir(world.paths.run()).unwrap().count(), 0);

            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            // A second owner of the same session steps back at once.
            within(serve(world.options("s1"))).await.unwrap();
            client.turn("first").await;
            let history = client
                .conn
                .list_sessions(acp::ListSessionsRequest::new().cwd(world.workspace.clone()))
                .await
                .unwrap();
            assert_eq!(history.sessions.len(), 1);
            assert_eq!(history.sessions[0].session_id.to_string(), "s1");
            assert_eq!(history.sessions[0].title.as_deref(), Some("first"));
            assert!(history.sessions[0].updated_at.is_some());
            assert_eq!(world.model.requests.lock().unwrap().len(), 1);
            client.close();
            within(owner).await.unwrap().unwrap();

            let wrong_workspace = Options {
                resume: true,
                workspace: world.root.clone(),
                ..world.options("s1")
            };
            assert!(serve(wrong_workspace)
                .await
                .unwrap_err()
                .contains("another workspace"));
            let resumed = Options {
                resume: true,
                ..world.options("s1")
            };
            let owner = spawn_local(serve(resumed));
            let mut client = world.connect("s1", true).await;
            client.load("s1", &world.workspace).await.unwrap();
            eventually("the history is replayed", || {
                client.seen.kinds().len() == 2 && !client.seen.usage.borrow().is_empty()
            })
            .await;
            let usage = client
                .seen
                .usage
                .borrow()
                .iter()
                .find(|u| u["sessionUpdate"] == "usage_update")
                .cloned()
                .unwrap();
            assert!(usage["used"].as_u64().unwrap() > 0);
            assert_eq!(usage["size"], 262_144);
            assert_eq!(client.seen.said("user_message_chunk"), "first");
            assert_eq!(client.seen.said("agent_message_chunk"), "First answer.");
            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["task"], Value::Null);

            client.turn("second").await;
            let (_, messages) = world.request(1);
            let said: Vec<&str> = messages[1..]
                .iter()
                .filter(|message| message.control.is_none())
                .map(|m| m.content.as_str())
                .collect();
            assert_eq!(said, ["first", "First answer.", "second"]);
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bridge_carries_whole_turns() {
    let world = World::new("ask_user", None, |index| match index {
        0 => write("a.txt"),
        _ => Turn::Text("Done."),
    });
    LocalSet::new()
        .run_until(async {
            let (near_read, far_write) = tokio::io::duplex(1 << 16);
            let (far_read, near_write) = tokio::io::duplex(1 << 16);
            let sessions = Rc::new(RefCell::new(Vec::new()));
            let opened = sessions.clone();
            let connector = &world;
            let history_dir = world.paths.conversations();
            let bridge = mindcode_acp::bridge(
                far_read,
                far_write,
                move |session, cwd, resume| {
                    opened.borrow_mut().push((session.clone(), resume));
                    async move {
                        assert_eq!(cwd, connector.workspace);
                        connector.open(&session, resume).await
                    }
                },
                move |request| mindcode_server::list_sessions(history_dir.clone(), request),
            );
            let turn = async {
                let mut client = Client::open(near_read, near_write, true, false).await;
                client.seen.decision.set(Some("allow"));
                let created = client.create(&world.workspace).await;
                let session = created.session_id.to_string();
                assert_eq!(*sessions.borrow(), [(session.clone(), false)]);
                assert_eq!(client.turn("write").await, acp::StopReason::EndTurn);
                assert_eq!(world.file("a.txt").as_deref(), Some("written"));
                assert_eq!(client.seen.permissions.borrow().len(), 1);
                let steer =
                    json!({"sessionId": session, "taskId": "none", "runNumber": 1, "text": "x"});
                assert!(client.ext(ext::STEER, steer).await.is_err());

                // The same connection can open the session a second time.
                client.seen.updates.borrow_mut().clear();
                client.load(&session, &world.workspace).await.unwrap();
                eventually("the history is replayed", || client.seen.kinds().len() == 3).await;
                assert_eq!(sessions.borrow().len(), 1);
                let unknown = client.load("nowhere", &world.workspace).await.unwrap_err();
                assert!(
                    unknown.to_string().contains("session nowhere not found"),
                    "{unknown}"
                );
            };
            tokio::select! {
                _ = turn => {}
                result = bridge => panic!("the bridge stopped: {result:?}"),
            }
        })
        .await;
}

/// An MCP server with one tool, in shell.
const MCP_SERVER: &str = r#"
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\),.*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) reply '{}' ;;
    *'"method":"tools/list"'*) reply '{"tools":[{"name":"ping","annotations":{"readOnlyHint":true}}]}' ;;
    *'"method":"tools/call"'*) reply '{"content":[{"type":"text","text":"pong"}]}' ;;
  esac
done
"#;

#[tokio::test(flavor = "multi_thread")]
async fn skills_and_mcp_servers_extend_the_agent() {
    let world = World::new("ask_user", None, |index| match index {
        0 => Turn::Call("skill_read", json!({"skill": "review", "path": "SKILL.md"})),
        1 => Turn::Call(
            "skill_read",
            json!({"skill": "review", "path": "references/checklist.md"}),
        ),
        2 => Turn::Call("mcp_fake_ping", json!({})),
        _ => Turn::Text("Done."),
    });
    let skill = world.workspace.join(".agents/skills/review");
    fs::create_dir_all(&skill).unwrap();
    let entry = "---\ndescription: Review a change.\n---\nReview carefully.\n";
    fs::write(skill.join("SKILL.md"), entry).unwrap();
    fs::create_dir(skill.join("references")).unwrap();
    fs::write(
        skill.join("references/checklist.md"),
        "Check behaviour and tests.\n",
    )
    .unwrap();
    let global = world.paths.skills().join("review");
    fs::create_dir_all(&global).unwrap();
    fs::write(
        global.join("SKILL.md"),
        "---\ndescription: Hidden global review.\n---\nWrong body.\n",
    )
    .unwrap();
    fs::write(
        world.paths.config_dir.join("settings.toml"),
        format!(
            "[skills]\ndirectories = {}\n",
            json!([".agents/skills", world.paths.skills()])
        ),
    )
    .unwrap();
    let script = world.root.join("mcp.sh");
    fs::write(&script, MCP_SERVER).unwrap();
    let servers = json!({"servers": {
        "fake": {"command": "/bin/sh", "args": [script]},
        "broken": {"command": world.root.join("missing")},
    }});
    fs::write(world.paths.mcp(), servers.to_string()).unwrap();
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            client.seen.decision.set(Some("allow"));
            assert_eq!(client.turn("review").await, acp::StopReason::EndTurn);

            // The skill is listed up front and read on demand.
            let (_, messages) = world.request(1);
            let updates = skill_updates(&messages);
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0]["added"][0]["name"], "review");
            assert_eq!(updates[0]["added"][0]["description"], "Review a change.");
            assert_eq!(
                updates[0]["added"][0]["source"],
                skill.join("SKILL.md").display().to_string()
            );
            assert!(!updates[0].to_string().contains("Review carefully."));
            assert!(!updates[0]
                .to_string()
                .contains("Check behaviour and tests."));
            assert!(!mentions(&messages, "Hidden global review."));
            assert!(!messages[0].content.contains("Review a change."));
            assert!(messages
                .last()
                .unwrap()
                .content
                .contains("Review carefully."));
            let (_, messages) = world.request(2);
            assert!(messages
                .last()
                .unwrap()
                .content
                .contains("Check behaviour and tests."));
            // Reading a skill needs no permission; a tool of an MCP server
            // does, whatever the server says about it.
            let permissions = client.seen.permissions.borrow().clone();
            assert_eq!(permissions.len(), 1);
            assert_eq!(permissions[0]["toolCall"]["title"], "mcp_fake_ping");
            let (_, messages) = world.request(3);
            assert!(messages.last().unwrap().content.contains("pong"));
            let tools = world.tools();
            assert!(tools.contains(&"skill_read".to_string()), "{tools:?}");
            assert!(tools.contains(&"mcp_fake_ping".to_string()), "{tools:?}");

            // A server that does not start is only noted.
            let logs = world.log("s1");
            assert!(logs.contains("extension_problem") && logs.contains("MCP server broken"));
        })
        .await;
}

#[tokio::test]
async fn only_configured_skill_directories_are_scanned() {
    for enabled in [false, true] {
        let world = World::new("ask_user", None, |_| Turn::Text("Done."));
        let unlisted = world.workspace.join(".agents/skills/unlisted");
        fs::create_dir_all(&unlisted).unwrap();
        fs::write(
            unlisted.join("SKILL.md"),
            "---\ndescription: Unlisted workspace skill.\n---\n",
        )
        .unwrap();
        let directory = world.root.join("extra-skills");
        let listed = directory.join("listed");
        fs::create_dir_all(&listed).unwrap();
        fs::write(
            listed.join("SKILL.md"),
            "---\ndescription: Configured skill.\n---\n",
        )
        .unwrap();
        if enabled {
            fs::write(
                world.paths.config_dir.join("settings.toml"),
                format!("[skills]\ndirectories = {}\n", json!([directory])),
            )
            .unwrap();
        }
        LocalSet::new()
            .run_until(async {
                world.start("s1");
                let mut client = world.connect("s1", true).await;
                client.create(&world.workspace).await;
                assert_eq!(client.turn("hello").await, acp::StopReason::EndTurn);
                let (_, messages) = world.request(0);
                assert!(!mentions(&messages, "Unlisted workspace skill."));
                assert_eq!(mentions(&messages, "Configured skill."), enabled);
                assert!(world.tools().contains(&"skill_read".to_string()));
            })
            .await;
    }
}

#[tokio::test]
async fn skill_updates_precede_new_task_inputs_without_reordering_history() {
    let world = World::new("full_accept", None, |_| Turn::Text("Done."));
    let skills = world.workspace.join("skills");
    let review = skills.join("review");
    fs::create_dir_all(&review).unwrap();
    fs::write(
        review.join("SKILL.md"),
        "---\ndescription: Review changes.\n---\nRead this on demand.\n",
    )
    .unwrap();
    fs::write(
        world.paths.config_dir.join("settings.toml"),
        "[skills]\ndirectories = [\"skills\"]\n",
    )
    .unwrap();
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            assert_eq!(client.turn("first").await, acp::StopReason::EndTurn);
            let (_, first) = world.request(0);
            assert_eq!(first.len(), 3);
            assert_eq!(first[0].role, Role::System);
            assert_eq!(first[1].control, Some(ControlKind::Skills));
            assert_eq!(first[2], Message::user("first"));
            let initial = skill_updates(&first);
            assert_eq!(initial.len(), 1);
            assert_eq!(initial[0]["reset"], true);
            assert_eq!(initial[0]["added"][0]["name"], "review");

            let checks = skills.join("checks");
            fs::create_dir(&checks).unwrap();
            fs::write(
                checks.join("SKILL.md"),
                "---\ndescription: Run relevant checks.\n---\nRead this on demand.\n",
            )
            .unwrap();
            assert_eq!(client.turn("second").await, acp::StopReason::EndTurn);
            let (_, second) = world.request(1);
            assert_eq!(&second[..first.len()], first.as_slice());
            assert_eq!(second[first.len()], Message::assistant("Done."));
            assert_eq!(second[first.len() + 1].control, Some(ControlKind::Skills));
            assert_eq!(second[first.len() + 2], Message::user("second"));
            assert_eq!(second.len(), first.len() + 3);
            let updates = skill_updates(&second);
            assert_eq!(updates.len(), 2);
            assert_eq!(updates[1]["reset"], false);
            assert_eq!(updates[1]["added"].as_array().unwrap().len(), 1);
            assert_eq!(updates[1]["added"][0]["name"], "checks");

            assert_eq!(client.turn("third").await, acp::StopReason::EndTurn);
            let (_, third) = world.request(2);
            assert_eq!(&third[..second.len()], second.as_slice());
            assert_eq!(third[second.len()], Message::assistant("Done."));
            assert_eq!(third[second.len() + 1], Message::user("third"));
            assert_eq!(third.len(), second.len() + 2);
            assert_eq!(skill_updates(&third), updates);
            assert!(third
                .iter()
                .all(|message| message.control != Some(ControlKind::Environment)));

            client.close();
            within(owner).await.unwrap().unwrap();
            let store = mindcode_session::ConversationStore::new(world.paths.conversations());
            let saved = store.load("s1").unwrap().unwrap();
            let mut expected: Vec<_> = third.into_iter().skip(1).collect();
            expected.push(Message::assistant("Done."));
            assert_eq!(saved.rollout, expected);
        })
        .await;
}

#[tokio::test]
async fn skills_refresh_between_model_steps_and_tools_share_the_catalog() {
    let world = World::scripted("full_accept", None, |index, messages| {
        let updates = skill_updates(messages);
        match index {
            0 => {
                assert_eq!(updates.len(), 1);
                assert_eq!(updates[0]["reset"], true);
                assert_eq!(updates[0]["added"], json!([]));
                Turn::Call(
                    "write",
                    json!({
                        "path": "skills/review/SKILL.md",
                        "content": "---\ndescription: First review.\n---\nFirst body.\n",
                    }),
                )
            }
            1 => {
                assert_eq!(updates.len(), 2);
                assert_eq!(updates[1]["reset"], false);
                assert_eq!(updates[1]["added"][0]["name"], "review");
                assert!(!updates[1].to_string().contains("First body."));
                Turn::Call("skill_read", json!({"skill":"review", "path":"SKILL.md"}))
            }
            2 => {
                assert_eq!(updates.len(), 2);
                assert!(messages.last().unwrap().content.contains("First body."));
                Turn::Call(
                    "write",
                    json!({
                        "path": "skills/review/SKILL.md",
                        "content": "---\ndescription: Revised review.\n---\nRevised body.\n",
                    }),
                )
            }
            3 => {
                assert_eq!(updates.len(), 3);
                assert_eq!(updates[2]["updated"][0]["description"], "Revised review.");
                Turn::Call(
                    "command",
                    json!({
                        "command":"mv skills/review skills/replacement", "mode":"completion",
                    }),
                )
            }
            4 => {
                assert_eq!(updates.len(), 4);
                assert_eq!(updates[3]["removed"], json!(["review"]));
                assert_eq!(updates[3]["added"][0]["name"], "replacement");
                Turn::Call(
                    "skill_read",
                    json!({"skill":"replacement", "path":"SKILL.md"}),
                )
            }
            5 => {
                assert_eq!(updates.len(), 4);
                assert!(messages.last().unwrap().content.contains("Revised body."));
                Turn::Call(
                    "command",
                    json!({
                        "command":"rm skills/replacement/SKILL.md", "mode":"completion",
                    }),
                )
            }
            6 => {
                assert_eq!(updates.len(), 5);
                assert_eq!(updates[4]["removed"], json!(["replacement"]));
                Turn::Call(
                    "skill_read",
                    json!({"skill":"replacement", "path":"SKILL.md"}),
                )
            }
            _ => {
                assert_eq!(updates.len(), 5);
                assert!(messages.last().unwrap().content.contains("unknown_skill"));
                Turn::Text("Done.")
            }
        }
    });
    fs::write(
        world.paths.config_dir.join("settings.toml"),
        "[skills]\ndirectories = [\"skills\"]\n",
    )
    .unwrap();
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            assert_eq!(
                client.turn("refresh skills").await,
                acp::StopReason::EndTurn
            );
            assert_eq!(client.seen.runs.borrow().len(), 1);
            assert_eq!(world.model.requests.lock().unwrap().len(), 8);
            {
                let requests = world.model.requests.lock().unwrap();
                assert!(requests
                    .iter()
                    .all(|(_, messages)| messages[0] == requests[0].1[0]));
            }
            client.close();
            within(owner).await.unwrap().unwrap();
            let store = mindcode_session::ConversationStore::new(world.paths.conversations());
            let saved = store.load("s1").unwrap().unwrap();
            assert_eq!(skill_updates(&saved.context()).len(), 5);
        })
        .await;
}

#[tokio::test]
async fn skill_disclosure_survives_engine_replacement_and_owner_restart() {
    let world = World::scripted("ask_user", None, |index, messages| {
        let updates = skill_updates(messages);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["added"][0]["name"], "review");
        if index % 2 == 0 {
            Turn::Call("skill_read", json!({"skill":"review", "path":"SKILL.md"}))
        } else {
            assert!(messages.last().unwrap().content.contains("Read on demand."));
            Turn::Text("Done.")
        }
    });
    let skill = world.workspace.join("skills/review");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: Review.\n---\nRead on demand.\n",
    )
    .unwrap();
    fs::write(
        world.paths.config_dir.join("settings.toml"),
        "[skills]\ndirectories = [\"skills\"]\n",
    )
    .unwrap();
    LocalSet::new()
        .run_until(async {
            let owner = world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            assert_eq!(client.turn("first").await, acp::StopReason::EndTurn);
            client.set("model", "fake/m2").await.unwrap();
            assert_eq!(client.turn("second").await, acp::StopReason::EndTurn);
            assert_eq!(world.request(2).0, "m2");
            client.close();
            within(owner).await.unwrap().unwrap();

            let mut options = world.options("s1");
            options.resume = true;
            let owner = spawn_local(serve(options));
            let mut client = world.connect("s1", true).await;
            client.load("s1", &world.workspace).await.unwrap();
            assert_eq!(client.turn("third").await, acp::StopReason::EndTurn);
            assert_eq!(world.model.requests.lock().unwrap().len(), 6);
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

fn skill_updates(messages: &[Message]) -> Vec<Value> {
    messages
        .iter()
        .filter(|message| message.control == Some(ControlKind::Skills))
        .map(|message| serde_json::from_str(&message.content).unwrap())
        .collect()
}

fn is_child(messages: &[Message]) -> bool {
    messages.iter().any(|message| {
        message.role == Role::User
            && message.control.is_none()
            && message
                .content
                .starts_with("Task delegated by the main agent:\n")
    })
}

fn mentions(messages: &[Message], text: &str) -> bool {
    messages
        .iter()
        .any(|message| message.content.contains(text))
}

fn results(messages: &[Message]) -> usize {
    let results = messages.iter().filter(|m| m.role == Role::Tool);
    results.count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_is_shared_with_a_child_agent() {
    let world = World::scripted("ask_user", None, |_, messages| {
        if is_child(messages) {
            return match results(messages) {
                0 => write("child.txt"),
                _ => Turn::Text("child.txt is written."),
            };
        }
        if mentions(messages, "\"kind\":\"task_completed\"") {
            Turn::Text("All done.")
        } else if mentions(messages, "has not finished its task") {
            Turn::Call("wait_agent", json!({}))
        } else if results(messages) > 0 {
            Turn::Text("Done early.")
        } else {
            let task = json!({"task": "write child.txt", "name": "writer"});
            Turn::Call("spawn_agent", task)
        }
    });
    fs::write(
        world.workspace.join("AGENTS.md"),
        "Use the project rules for delegated work.\n",
    )
    .unwrap();
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            client.seen.decision.set(Some("allow"));
            let hold = Rc::new(Semaphore::new(0));
            client.seen.hold.replace(Some(hold.clone()));
            let turn = spawn_local(client.prompt("delegate"));

            // The child's write waits for the user, and the task for the child.
            eventually("the child asks", || {
                client.seen.permissions.borrow().len() == 1
            })
            .await;
            let told_to_wait = || {
                let requests = world.model.requests.lock().unwrap();
                let told = |(_, messages): &(String, Vec<Message>)| {
                    !is_child(messages) && mentions(messages, "has not finished its task")
                };
                requests.iter().any(told)
            };
            eventually("the early answer is refused", told_to_wait).await;
            assert_eq!(world.file("child.txt"), None);
            hold.add_permits(1);

            let reason = within(turn).await.unwrap().unwrap().stop_reason;
            assert_eq!(reason, acp::StopReason::EndTurn);
            assert_eq!(world.file("child.txt").as_deref(), Some("written"));
            let permissions = client.seen.permissions.borrow().clone();
            assert_eq!(permissions.len(), 1);
            assert_eq!(permissions[0]["toolCall"]["title"], "[a1] write child.txt");
            assert!(client
                .seen
                .said("agent_message_chunk")
                .ends_with("All done."));

            // The report reached the main agent as a message of the child.
            let requests = world.model.requests.lock().unwrap().clone();
            let (_, last) = requests.last().unwrap();
            let report = last.iter().find(|m| m.content.contains("task_completed"));
            let report: Value = serde_json::from_str(&report.unwrap().content).unwrap();
            assert_eq!(report["sender"], "a1");
            assert_eq!(report["body"], "child.txt is written.");
            // Both agents share the system context; the child cannot delegate in turn.
            let tools = world.model.tools.lock().unwrap().clone();
            let child = requests.iter().position(|(_, m)| is_child(m)).unwrap();
            let (_, briefed) = &requests[child];
            assert_eq!(briefed[0], requests[0].1[0]);
            assert!(!mentions(
                briefed,
                "Use the project rules for delegated work."
            ));
            assert!(briefed
                .iter()
                .all(|message| message.control != Some(ControlKind::Environment)));
            assert_eq!(briefed[1].control, Some(ControlKind::Skills));
            assert_eq!(
                briefed[2].content,
                "Task delegated by the main agent:\nwrite child.txt"
            );
            let offered = |index: usize, name: &str| tools[index].iter().any(|tool| tool == name);
            assert!(offered(child, "send_message") && offered(child, "write"));
            assert!(!offered(child, "spawn_agent") && !offered(child, "followup_task"));
            for name in [
                "spawn_agent",
                "send_message",
                "followup_task",
                "wait_agent",
                "interrupt_agent",
                "list_agents",
            ] {
                assert!(offered(0, name), "{name}");
            }
            // To the provider the child is a session of its own, named like one.
            let sessions = world.model.session_ids.lock().unwrap().clone();
            assert_eq!(sessions[0].as_deref(), Some("s1"));
            let own = sessions[child].as_deref().unwrap();
            assert!(own.starts_with("ses-") && own.len() == 32, "{own}");
            let log = world.log("s1");
            assert!(log.contains("\"kind\":\"agent_task\"") && log.contains("\"agent\":\"a1\""));
        })
        .await;
}

/// The ID a permission prompt was sent with.
fn asked(client: &Client, index: usize) -> String {
    let permissions = client.seen.permissions.borrow();
    let request = &permissions[index]["_meta"]["mindcode"]["requestId"];
    request.as_str().expect("a request ID").to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_nobody_answered_in_time_is_closed_for_the_client() {
    let world = World::scripted("ask_user", None, |_, messages| {
        if is_child(messages) {
            return match results(messages) {
                0 => write("child.txt"),
                _ => Turn::Text("Nobody allowed the write."),
            };
        }
        if mentions(messages, "\"kind\":\"task_completed\"") {
            Turn::Text("All done.")
        } else if results(messages) > 0 {
            Turn::Call("wait_agent", json!({}))
        } else {
            Turn::Call("spawn_agent", json!({"task": "write child.txt"}))
        }
    });
    fs::write(
        world.paths.config_dir.join("settings.toml"),
        "[skills]\ndirectories = []\n[approval]\npermission_timeout_s = 0.3\n",
    )
    .unwrap();
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            client.seen.decision.set(Some("allow"));
            let hold = Rc::new(Semaphore::new(0));
            client.seen.hold.replace(Some(hold.clone()));

            // The child's tool calls are not shown, so nothing else tells the
            // client that the prompt it still shows has timed out.
            assert_eq!(client.turn("delegate").await, acp::StopReason::EndTurn);
            assert_eq!(client.seen.permissions.borrow().len(), 1);
            let request = asked(&client, 0);
            eventually("the client is told", || {
                *client.seen.closed.borrow() == [request.clone()]
            })
            .await;

            // An answer that comes anyway decides nothing.
            hold.add_permits(1);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(world.file("child.txt"), None);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_decided_by_one_client_is_closed_for_the_others() {
    let world = World::new("ask_user", None, |index| match index {
        0 => write("a.txt"),
        _ => Turn::Text("Done."),
    });
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut silent = world.connect("s1", true).await;
            silent.create(&world.workspace).await;
            silent.seen.hold.replace(Some(Rc::new(Semaphore::new(0))));
            let mut deciding = world.connect("s1", true).await;
            deciding.load("s1", &world.workspace).await.unwrap();
            deciding.seen.decision.set(Some("allow"));

            assert_eq!(silent.turn("write").await, acp::StopReason::EndTurn);
            assert_eq!(world.file("a.txt").as_deref(), Some("written"));
            let request = asked(&silent, 0);
            eventually("the silent client is told", || {
                *silent.seen.closed.borrow() == [request.clone()]
            })
            .await;
            // The client that decided needs no telling.
            assert_eq!(asked(&deciding, 0), request);
            assert!(deciding.seen.closed.borrow().is_empty());
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn children_are_answered_and_interrupted() {
    fn outputs(messages: &[Message]) -> Vec<Value> {
        messages
            .iter()
            .filter(|message| message.role == Role::Tool)
            .map(|message| {
                let output: Value = serde_json::from_str(&message.content).unwrap();
                assert_eq!(output["ok"], true, "{output}");
                output["result"].clone()
            })
            .collect()
    }

    fn received(messages: &[Message], sender: &str, kind: &str) -> bool {
        messages
            .iter()
            .filter(|message| message.control == Some(ControlKind::Inbox))
            .any(|message| {
                let notice: Value = serde_json::from_str(&message.content).unwrap();
                notice["sender"] == sender && notice["kind"] == kind
            })
    }

    for early_question in [true, false] {
        let question = Arc::new(Semaphore::new(usize::from(early_question)));
        let release_question = question.clone();
        let world = World::scripted("full_accept", None, move |_, messages| {
            if is_child(messages) {
                return if messages.iter().any(|message| {
                    message.role == Role::User
                        && message.control.is_none()
                        && message.content == "Task delegated by the main agent:\nsleep"
                }) {
                    Turn::Hang
                } else if mentions(messages, "Blue") {
                    Turn::Text("Blue it is.")
                } else {
                    Turn::CallAfter(
                        question.clone(),
                        "ask_user",
                        json!({
                            "question": "Which colour?",
                            "options": [
                                {"label": "Blue", "description": "Keep the existing palette."},
                                {"label": "Green"},
                            ],
                        }),
                    )
                };
            }
            let outputs = outputs(messages);
            let has = |key: &str, value: &str| outputs.iter().any(|output| output[key] == value);
            let asked = received(messages, "a1", "question");
            if !has("agent_id", "a1") {
                Turn::Call("spawn_agent", json!({"task": "ask for a colour"}))
            } else if !has("agent_id", "a2") {
                // In this case the question is already in context before both children exist.
                if early_question && !asked {
                    Turn::Call("wait_agent", json!({}))
                } else {
                    Turn::Call("spawn_agent", json!({"task": "sleep"}))
                }
            } else if !has("instruction", "answered") {
                if asked {
                    Turn::Call(
                        "followup_task",
                        json!({"target": "a1", "instruction": "Blue"}),
                    )
                } else {
                    Turn::Call("wait_agent", json!({}))
                }
            } else if !has("status", "CANCELLED") {
                Turn::Call("interrupt_agent", json!({"target": "a2"}))
            } else if !received(messages, "a1", "task_completed")
                || !received(messages, "a2", "task_cancelled")
            {
                Turn::Call("wait_agent", json!({}))
            } else if !has("you", "main") {
                Turn::Call("list_agents", json!({}))
            } else {
                Turn::Text("Both settled.")
            }
        });
        LocalSet::new()
            .run_until(async {
                let owner = world.start("s1");
                let mut client = world.connect("s1", true).await;
                client.create(&world.workspace).await;
                let turn = spawn_local(client.prompt("delegate"));
                if !early_question {
                    eventually("main starts waiting before the child asks", || {
                        let updates = client.seen.updates.borrow();
                        updates
                            .iter()
                            .filter(|call| call["title"] == "wait_agent")
                            .any(|call| {
                                updates.iter().any(|update| {
                                    update["toolCallId"] == call["toolCallId"]
                                        && update["status"] == "in_progress"
                                })
                            })
                    })
                    .await;
                    assert!(!turn.is_finished());
                    release_question.add_permits(1);
                }
                assert_eq!(
                    within(turn).await.unwrap().unwrap().stop_reason,
                    acp::StopReason::EndTurn
                );
                client.says("agent_message_chunk", "Both settled.").await;
                // The child's question went to the agent it works for.
                assert!(client.seen.questions.borrow().is_empty());
                assert!(client.seen.permissions.borrow().is_empty());

                let requests = world.model.requests.lock().unwrap().clone();
                let (_, both_started) = requests
                    .iter()
                    .find(|(_, messages)| {
                        !is_child(messages)
                            && outputs(messages)
                                .iter()
                                .any(|output| output["agent_id"] == "a2")
                    })
                    .unwrap();
                assert_eq!(received(both_started, "a1", "question"), early_question);
                let (_, last) = requests.last().unwrap();
                let questions: Vec<Value> = last
                    .iter()
                    .filter(|message| message.control == Some(ControlKind::Inbox))
                    .map(|message| serde_json::from_str::<Value>(&message.content).unwrap())
                    .filter(|notice| notice["kind"] == "question" && notice["sender"] == "a1")
                    .collect();
                assert_eq!(questions.len(), 1);
                assert_eq!(
                    questions[0]["body"],
                    "Which colour?\n\n1. Blue — Keep the existing palette.\n2. Green"
                );
                let answered = requests.iter().any(|(_, messages)| {
                    is_child(messages) && messages.last().unwrap().content == "Blue"
                });
                assert!(answered);
                let outputs = outputs(last);
                assert_eq!(
                    outputs
                        .iter()
                        .filter(|output| output["instruction"] == "answered")
                        .count(),
                    1
                );
                assert_eq!(
                    outputs
                        .iter()
                        .filter(
                            |output| output["agent_id"] == "a2" && output["status"] == "CANCELLED"
                        )
                        .count(),
                    1
                );
                let listed = outputs
                    .iter()
                    .find(|output| output["you"] == "main")
                    .unwrap();
                let children = listed["agents"].as_array().unwrap();
                let a1 = children
                    .iter()
                    .find(|child| child["agent_id"] == "a1")
                    .unwrap();
                let a2 = children
                    .iter()
                    .find(|child| child["agent_id"] == "a2")
                    .unwrap();
                assert_eq!(a1["status"], "COMPLETED");
                assert_eq!(a1["report"], "Blue it is.");
                assert_eq!(a2["status"], "CANCELLED");
                client.close();
                within(owner).await.unwrap().unwrap();
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_agent_hears_the_user_and_its_children_end_with_the_task() {
    let world = World::scripted("full_accept", None, |_, messages| {
        if is_child(messages) {
            Turn::Hang
        } else if results(messages) == 0 {
            Turn::Call("spawn_agent", json!({"task": "sleep"}))
        } else {
            Turn::Call("wait_agent", json!({}))
        }
    });
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            let turn = spawn_local(client.prompt("delegate"));
            let waiting = |count: usize| {
                let requests = world.model.requests.lock().unwrap();
                let mut root = requests.iter().filter(|(_, messages)| !is_child(messages));
                root.next_back().is_some_and(|(_, m)| results(m) == count)
            };
            eventually("the agent waits for its child", || waiting(1)).await;

            // What the user adds does not wait for the child.
            client.ran(&[1]).await;
            let run = client.seen.runs.borrow()[0].clone();
            let steer = json!({"sessionId": "s1", "taskId": run["taskId"], "runNumber": 1,
                "text": "look up"});
            client.ext(ext::STEER, steer).await.unwrap();
            eventually("the agent reads it", || {
                let requests = world.model.requests.lock().unwrap();
                let (_, messages) = requests.last().unwrap();
                messages.last().unwrap().content == "look up"
            })
            .await;
            eventually("the agent waits again", || waiting(2)).await;

            let cancel = acp::CancelNotification::new(client.session.clone());
            client.conn.cancel(cancel).await.unwrap();
            let reason = within(turn).await.unwrap().unwrap().stop_reason;
            assert_eq!(reason, acp::StopReason::Cancelled);
            eventually("the child is dismissed", || {
                let log = world.log("s1");
                let ended = |line: &str| {
                    line.contains("\"agent\":\"a1\"") && line.contains("\"status\":\"CANCELLED\"")
                };
                log.lines().any(ended)
            })
            .await;
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_share_one_allowance_of_steps() {
    let world = World::scripted("full_accept", None, |_, messages| {
        if is_child(messages) {
            Turn::Call("list_agents", json!({}))
        } else if !mentions(messages, "go on") {
            match results(messages) {
                0 => Turn::Call("spawn_agent", json!({"task": "keep looking"})),
                _ => Turn::Call("wait_agent", json!({})),
            }
        } else if mentions(messages, "\"kind\":\"task_cancelled\"") {
            Turn::Text("Stopped it.")
        } else {
            Turn::Call("interrupt_agent", json!({"target": "a1"}))
        }
    });
    let settings = "[task]\nmax_total_steps = 4\n[skills]\ndirectories = []\n";
    fs::write(world.paths.config_dir.join("settings.toml"), settings).unwrap();
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;

            // Both agents share four steps regardless of which runs first.
            let reason = client.turn("delegate").await;
            assert_eq!(reason, acp::StopReason::MaxTurnRequests);
            eventually("the child exhausts the shared allowance", || {
                world.log("s1").lines().any(|line| {
                    line.contains("\"kind\":\"agent_task\"")
                        && line.contains("\"agent\":\"a1\"")
                        && line.contains("\"status\":\"PAUSED_DECISION\"")
                })
            })
            .await;
            let requests = world.model.requests.lock().unwrap().clone();
            assert_eq!(requests.len(), 4);
            let children = requests.iter().filter(|(_, messages)| is_child(messages));
            let initial_child_steps = children.count();
            assert!((1..=3).contains(&initial_child_steps));

            // Going on grants the allowance anew; the child stays paused
            // until the agent decides about it.
            assert_eq!(client.turn("go on").await, acp::StopReason::EndTurn);
            let requests = world.model.requests.lock().unwrap().clone();
            let (_, last) = requests.last().unwrap();
            let paused = last
                .iter()
                .find(|m| m.content.contains("\"kind\":\"task_paused\""));
            let paused: Value = serde_json::from_str(&paused.unwrap().content).unwrap();
            assert_eq!(paused["body"], "RESOURCE_LIMIT");
            let children = requests.iter().filter(|(_, messages)| is_child(messages));
            assert_eq!(children.count(), initial_child_steps);
            // The interruption has taken effect by the time it returns.
            assert_eq!(requests.len(), 6);
            assert!(mentions(last, "\"status\":\"CANCELLED\""));
            assert!(client
                .seen
                .said("agent_message_chunk")
                .ends_with("Stopped it."));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_has_five_children_that_exchange_messages() {
    let world = World::scripted("full_accept", None, |_, messages| {
        if is_child(messages) {
            return match results(messages) {
                0 => Turn::Call(
                    "send_message",
                    json!({"target": "main", "message": "hello"}),
                ),
                _ => Turn::Text("ok"),
            };
        }
        let finished = messages
            .iter()
            .filter(|m| m.content.contains("\"kind\":\"task_completed\""));
        match results(messages) {
            spawned @ 0..=5 => {
                let task = json!({"task": format!("say hello, number {spawned}")});
                Turn::Call("spawn_agent", task)
            }
            _ if finished.count() < 5 => Turn::Call("wait_agent", json!({})),
            _ if !mentions(messages, "\"to\":\"a1\"") => {
                let thanks = json!({"target": "a1", "message": "thanks"});
                Turn::Call("send_message", thanks)
            }
            _ if !mentions(messages, "there is no agent") => {
                let lost = json!({"target": "a9", "message": "anyone?"});
                Turn::Call("send_message", lost)
            }
            _ => Turn::Text("Done."),
        }
    });
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            assert_eq!(client.turn("delegate").await, acp::StopReason::EndTurn);
            client.says("agent_message_chunk", "Done.").await;

            let requests = world.model.requests.lock().unwrap().clone();
            let (_, last) = requests.last().unwrap();
            let refused: Vec<&Message> = last
                .iter()
                .filter(|m| m.content.contains("too_many_agents"))
                .collect();
            assert_eq!(refused.len(), 1);
            let mut greeted: Vec<String> = last
                .iter()
                .filter(|m| m.content.contains("\"kind\":\"message\""))
                .map(|m| {
                    let message: Value = serde_json::from_str(&m.content).unwrap();
                    assert_eq!(message["body"], "hello");
                    message["sender"].as_str().unwrap().to_string()
                })
                .collect();
            greeted.sort();
            assert_eq!(greeted, ["a1", "a2", "a3", "a4", "a5"]);
            // A message does not put an agent to work.
            let thanked = last.iter().find(|m| m.content.contains("\"to\":\"a1\""));
            assert!(thanked
                .unwrap()
                .content
                .contains("the agent is not working"));
            let children = requests.iter().filter(|(_, messages)| is_child(messages));
            assert_eq!(children.count(), 10);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn identified_follow_up_is_delivered_after_the_current_reply_and_echoed_once() {
    let gate = Arc::new(Semaphore::new(0));
    let world = World::new("full_accept", Some(gate.clone()), |index| {
        if index == 0 {
            Turn::Text("First reply.")
        } else {
            Turn::Text("Follow up reply.")
        }
    });
    LocalSet::new()
        .run_until(async {
            world.start("s1");
            let mut client = world.connect("s1", true).await;
            client.create(&world.workspace).await;
            let turn = spawn_local(client.prompt("first"));
            eventually("first model request", || {
                world.model.requests.lock().unwrap().len() == 1
            })
            .await;
            client.ran(&[1]).await;
            let accepted = client
                .ext(
                    ext::STEER,
                    json!({
                        "sessionId":"s1", "taskId":client.seen.runs.borrow()[0]["taskId"],
                        "runNumber":1, "text":"follow up", "inputId":"queued-input"
                    }),
                )
                .await
                .unwrap();
            assert_eq!(accepted["queued"], true);
            assert_eq!(client.seen.said("user_message_chunk"), "");
            gate.add_permits(2);
            assert_eq!(
                within(turn).await.unwrap().unwrap().stop_reason,
                acp::StopReason::EndTurn
            );
            client.says("user_message_chunk", "follow up").await;
            let updates = client.seen.updates.borrow();
            let delivered: Vec<_> = updates
                .iter()
                .filter(|update| update["sessionUpdate"] == "user_message_chunk")
                .collect();
            assert_eq!(delivered.len(), 1);
            assert_eq!(delivered[0]["_meta"]["mindcode"]["inputId"], "queued-input");
            drop(updates);
            let (_, messages) = world.request(1);
            let said: Vec<_> = messages
                .iter()
                .skip(1)
                .filter(|message| message.control.is_none())
                .map(|message| message.content.as_str())
                .collect();
            assert_eq!(said, ["first", "First reply.", "follow up"]);
            assert_eq!(world.model.requests.lock().unwrap().len(), 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_compaction_survives_disconnect_and_is_recovered_by_another_client() {
    let gate = Arc::new(Semaphore::new(0));
    let summary_gate = gate.clone();
    let world = World::new("full_accept", None, move |index| match index {
        0 => Turn::Text("Done."),
        1 => Turn::SummaryAfter(
            summary_gate.clone(),
            "## Goal\nThe user requested a large example. It was completed.",
        ),
        _ => panic!("unexpected request {index}"),
    });
    LocalSet::new()
        .run_until(async {
            let mut owner = world.start("s1");
            let mut client = tokio::select! {
                client = world.connect("s1", true) => client,
                ended = &mut owner => panic!("owner failed to start: {ended:?}"),
            };
            let welcome = client.create(&world.workspace).await;
            assert_eq!(welcome.meta.unwrap()["mindcode"]["compaction"], 1);
            assert_eq!(
                client.turn(&"example ".repeat(1000)).await,
                acp::StopReason::EndTurn
            );
            let conn = client.conn.clone();
            let pending = spawn_local(async move {
                conn.ext_method(acp::ExtRequest::new(
                    ext::COMPACT,
                    serde_json::value::to_raw_value(&json!({"sessionId":"s1"}))
                        .unwrap()
                        .into(),
                ))
                .await
            });
            eventually("compaction started", || {
                client.seen.compactions.borrow().len() == 1
            })
            .await;
            assert_eq!(client.seen.compactions.borrow()[0]["state"], "started");
            assert!(!pending.is_finished());
            client.close();
            pending.abort();
            // A summary is work even when the last client leaves and no Run is active.
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert!(!owner.is_finished());
            let mut watcher = world.connect("s1", true).await;
            let restored = watcher.load("s1", &world.workspace).await.unwrap();
            let metadata = &restored.meta.unwrap()["mindcode"];
            assert_eq!(metadata["compaction"], 1);
            assert_eq!(metadata["compactionStatus"]["state"], "started");
            assert!(watcher
                .ext(ext::COMPACT, json!({"sessionId":"s1"}))
                .await
                .is_err());
            assert!(watcher
                .set("model", &json!(["fake", "m2"]).to_string())
                .await
                .is_err());
            gate.add_permits(1);
            eventually("watcher sees completed compaction", || {
                watcher
                    .seen
                    .compactions
                    .borrow()
                    .iter()
                    .any(|status| status["state"] == "finished")
            })
            .await;
            let status = watcher.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["compaction"]["state"], "finished");
            assert!(
                status["compaction"]["afterTokens"].as_u64().unwrap()
                    < status["compaction"]["beforeTokens"].as_u64().unwrap()
            );
            let mut later = world.connect("s1", true).await;
            let restored = later.load("s1", &world.workspace).await.unwrap();
            assert_eq!(
                restored.meta.unwrap()["mindcode"]["compactionStatus"]["state"],
                "finished"
            );
            assert_eq!(world.model.requests.lock().unwrap().len(), 2);
            watcher.close();
            later.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_compaction_cancel_reaches_the_owner_without_an_active_run() {
    let gate = Arc::new(Semaphore::new(0));
    let world = World::new("full_accept", None, move |index| match index {
        0 => write("example.txt"),
        1 => Turn::SummaryAfter(gate.clone(), "## Goal\nComplete the example."),
        _ => panic!("unexpected request {index}"),
    });
    fs::write(
        world.paths.config_dir.join("settings.toml"),
        "[task]\nmax_total_steps = 1\n[skills]\ndirectories = []\n",
    )
    .unwrap();
    LocalSet::new()
        .run_until(async {
            let mut owner = world.start("s1");
            let mut client = tokio::select! {
                client = world.connect("s1", true) => client,
                ended = &mut owner => panic!("owner failed to start: {ended:?}"),
            };
            client.create(&world.workspace).await;
            assert_eq!(
                client.turn(&"example ".repeat(1000)).await,
                acp::StopReason::MaxTurnRequests
            );
            let before = client.ext(ext::STATUS, json!({})).await.unwrap();
            let conn = client.conn.clone();
            let pending = spawn_local(async move {
                conn.ext_method(acp::ExtRequest::new(
                    ext::COMPACT,
                    serde_json::value::to_raw_value(&json!({"sessionId":"s1"}))
                        .unwrap()
                        .into(),
                ))
                .await
            });
            eventually("compaction started", || {
                !client.seen.compactions.borrow().is_empty()
            })
            .await;
            let rejected = within(client.prompt("resume while compacting"))
                .await
                .unwrap_err();
            assert!(rejected.to_string().contains("compacting context"));
            client
                .conn
                .cancel(acp::CancelNotification::new("s1"))
                .await
                .unwrap();
            assert!(within(pending).await.unwrap().is_err());
            eventually("compaction cancelled", || {
                client.seen.compactions.borrow().len() == 2
            })
            .await;
            assert_eq!(client.seen.compactions.borrow()[1]["state"], "cancelled");
            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["compaction"]["state"], "cancelled");
            assert_eq!(status["task"], before["task"]);
            assert_eq!(status["task"]["status"], "PAUSED_DECISION");
            client
                .conn
                .cancel(acp::CancelNotification::new("s1"))
                .await
                .unwrap();
            let cancelled = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(cancelled["task"]["status"], "CANCELLED");
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_compaction_keeps_the_original_prompt_pending_until_the_task_finishes() {
    automatic_compaction(131_072, 48_000).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_compaction_uses_eighty_percent_of_a_small_window() {
    automatic_compaction(10_000, 3_000).await;
}

fn in_context_compaction_source(messages: &[Message]) -> &[Message] {
    let (instruction, source) = messages.split_last().unwrap();
    assert_eq!(instruction.role, Role::User);
    assert!(instruction.control.is_none());
    assert!(instruction
        .content
        .starts_with(include_str!("../../mindcode-provider/prompts/compact.md")));
    assert_eq!(source[0].role, Role::System);
    source
}

fn assert_skills_before_summary(messages: &[Message]) {
    let skills = messages
        .iter()
        .position(|message| message.control == Some(ControlKind::Skills))
        .unwrap();
    let summary = messages
        .iter()
        .position(|message| message.control == Some(ControlKind::Summary))
        .unwrap();
    assert_eq!(skills, 1);
    assert!(skills < summary);
    let update: Value = serde_json::from_str(&messages[skills].content).unwrap();
    assert_eq!(update["reset"], true);
}

async fn automatic_compaction(context_window: u64, evidence_repeats: usize) {
    let gate = Arc::new(Semaphore::new(0));
    let summary_gate = gate.clone();
    let world = World::new("full_accept", None, move |index| match index {
        0 => Turn::Call("read", json!({"path":"evidence.txt"})),
        1 => Turn::SummaryAfter(
            summary_gate.clone(),
            "## Goal\nThe file evidence.txt was read. Finish the user's task using the evidence.",
        ),
        2 => Turn::Text("Task completed after compaction."),
        _ => panic!("unexpected request {index}"),
    });
    fs::write(
        world.workspace.join("evidence.txt"),
        "evidence ".repeat(evidence_repeats),
    )
    .unwrap();
    let models = json!({"providers":{"fake":{"protocol":"openai-chat","base_url":"http://localhost","models":[{"id":"m1","context_window":context_window}]}}});
    fs::write(
        world.paths.config_dir.join("models.json"),
        models.to_string(),
    )
    .unwrap();
    LocalSet::new()
        .run_until(async {
            let mut owner = world.start("s1");
            let mut client = tokio::select! {
                client = world.connect("s1", true) => client,
                ended = &mut owner => panic!("owner failed to start: {ended:?}"),
            };
            client.create(&world.workspace).await;
            let prompt = spawn_local(client.prompt("Read evidence.txt and finish the task."));
            eventually("automatic compaction starts", || {
                !client.seen.compactions.borrow().is_empty()
            })
            .await;
            assert!(
                !prompt.is_finished(),
                "the original prompt ended at the context boundary"
            );
            assert_eq!(client.seen.compactions.borrow()[0]["trigger"], "automatic");
            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["task"]["status"], "RUNNING");
            let task_id = status["task"]["taskId"].clone();
            assert!(task_id.is_string());
            gate.add_permits(1);
            let response = within(prompt).await.unwrap().unwrap();
            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(response.stop_reason, acp::StopReason::EndTurn, "{status}");
            assert_eq!(status["task"]["taskId"], task_id);
            assert_eq!(status["task"]["status"], "COMPLETED");
            client
                .says("agent_message_chunk", "Task completed after compaction.")
                .await;
            eventually("automatic compaction finishes", || {
                client.seen.compactions.borrow().len() == 2
            })
            .await;
            assert_eq!(client.seen.compactions.borrow()[1]["state"], "finished");
            assert_eq!(world.model.requests.lock().unwrap().len(), 3);
            {
                let tools = world.model.tools.lock().unwrap();
                assert_eq!(tools[0].len(), 16);
                assert!(tools[0].iter().any(|name| name == "schedule_wakeup"));
                assert_eq!(tools[1], tools[0]);
                assert_eq!(tools[2], tools[0]);
            }
            let summary_budget = 4096.min(context_window / 8);
            let (_, summary_request) = world.request(1);
            assert!(summary_request
                .last()
                .unwrap()
                .content
                .contains(&format!("at most {summary_budget} tokens")));
            let source = in_context_compaction_source(&summary_request);
            let original_system = world.request(0).1[0].clone();
            assert_eq!(source[0], original_system);
            assert!(source
                .iter()
                .any(|message| message.control == Some(ControlKind::Skills)));
            let (_, continued) = world.request(2);
            assert_eq!(continued[0], original_system);
            assert_skills_before_summary(&continued);
            assert!(source.iter().any(|message| {
                message.role == Role::Assistant
                    && message.tool_calls
                        == [ToolCall {
                            id: "call0".into(),
                            name: "read".into(),
                            arguments: json!({"path":"evidence.txt"}),
                        }]
            }));
            assert!(source.iter().any(|message| {
                message.role == Role::Tool
                    && message.tool_call_id.as_deref() == Some("call0")
                    && message.content.contains("evidence")
            }));
            assert!(source
                .iter()
                .all(|message| message.control != Some(ControlKind::Environment)));
            {
                let notices = client.seen.compactions.borrow();
                let threshold = context_window * 80 / 100;
                assert!(notices[0]["beforeTokens"].as_u64().unwrap() >= threshold);
                assert!(notices[1]["afterTokens"].as_u64().unwrap() < threshold);
            }
            client.ran(&[1, 2]).await;
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_compaction_falls_back_once_when_the_provider_rejects_the_context() {
    let gate = Arc::new(Semaphore::new(0));
    let summary_gate = gate.clone();
    let world = World::new("full_accept", None, move |index| match index {
        0 => Turn::Call("read", json!({"path":"evidence.txt"})),
        1 => Turn::ContextOverflow,
        2 => Turn::SummaryAfter(
            summary_gate.clone(),
            "The evidence.txt read succeeded. Finish the task using the recorded evidence.",
        ),
        3 => Turn::Text("Task completed after fallback."),
        _ => panic!("unexpected request {index}"),
    });
    fs::write(
        world.workspace.join("evidence.txt"),
        "evidence ".repeat(3000),
    )
    .unwrap();
    let models = json!({"providers":{"fake":{"protocol":"openai-chat","base_url":"http://localhost","models":[{"id":"m1","context_window":10000}]}}});
    fs::write(
        world.paths.config_dir.join("models.json"),
        models.to_string(),
    )
    .unwrap();
    LocalSet::new()
        .run_until(async {
            let mut owner = world.start("s1");
            let mut client = tokio::select! {
                client = world.connect("s1", true) => client,
                ended = &mut owner => panic!("owner failed to start: {ended:?}"),
            };
            client.create(&world.workspace).await;
            let prompt = spawn_local(client.prompt("Read evidence.txt and finish the task."));
            eventually("standalone compaction starts", || {
                world.model.requests.lock().unwrap().len() == 3
            })
            .await;
            assert!(!prompt.is_finished());
            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["task"]["status"], "RUNNING");
            let task_id = status["task"]["taskId"].clone();
            let original_system = world.request(0).1[0].clone();
            let (_, primary) = world.request(1);
            let source = in_context_compaction_source(&primary);
            assert_eq!(source[0], original_system);
            assert!(source
                .iter()
                .any(|message| message.control == Some(ControlKind::Skills)));
            let (_, fallback) = world.request(2);
            assert_eq!(fallback.len(), 2);
            assert_eq!(fallback[0].role, Role::System);
            assert_ne!(fallback[0], original_system);
            assert!(fallback[0].content.starts_with(include_str!(
                "../../mindcode-provider/prompts/compact-standalone.md"
            )));
            assert_eq!(fallback[1].role, Role::User);
            let template: Value = serde_json::from_str(&fallback[1].content).unwrap();
            let historical: Vec<Message> =
                serde_json::from_value(template["conversation"].clone()).unwrap();
            let expected: Vec<_> = source
                .iter()
                .filter(|message| {
                    message.role != Role::System
                        && !matches!(
                            message.control,
                            Some(ControlKind::Skills | ControlKind::Environment)
                        )
                })
                .cloned()
                .collect();
            assert_eq!(historical, expected);
            assert!(historical.iter().any(|message| {
                message.role == Role::Assistant
                    && message.tool_calls
                        == [ToolCall {
                            id: "call0".into(),
                            name: "read".into(),
                            arguments: json!({"path":"evidence.txt"}),
                        }]
            }));
            assert!(historical.iter().any(|message| {
                message.role == Role::Tool
                    && message.tool_call_id.as_deref() == Some("call0")
                    && message.content.contains("evidence")
            }));
            assert_eq!(client.seen.compactions.borrow().len(), 1);
            assert_eq!(client.seen.compactions.borrow()[0]["state"], "started");
            gate.add_permits(1);
            assert_eq!(
                within(prompt).await.unwrap().unwrap().stop_reason,
                acp::StopReason::EndTurn
            );
            let status = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(status["task"]["taskId"], task_id);
            assert_eq!(status["task"]["status"], "COMPLETED");
            client
                .says("agent_message_chunk", "Task completed after fallback.")
                .await;
            eventually("fallback compaction finishes", || {
                client.seen.compactions.borrow().len() == 2
            })
            .await;
            assert_eq!(client.seen.compactions.borrow()[1]["state"], "finished");
            assert_eq!(world.model.requests.lock().unwrap().len(), 4);
            {
                let tools = world.model.tools.lock().unwrap();
                assert_eq!(tools[0].len(), 16);
                assert!(tools[0].iter().any(|name| name == "schedule_wakeup"));
                assert_eq!(tools[1], tools[0]);
                assert!(tools[2].is_empty());
                assert_eq!(tools[3], tools[0]);
            }
            assert!(primary
                .last()
                .unwrap()
                .content
                .contains("at most 1250 tokens"));
            assert!(fallback[0].content.contains("at most 1250 tokens"));
            let (_, continued) = world.request(3);
            assert_eq!(continued[0], original_system);
            assert_skills_before_summary(&continued);
            assert!(!continued.iter().any(|message| message.role == Role::Tool));
            let store = mindcode_session::ConversationStore::new(world.paths.conversations());
            let saved = store.load("s1").unwrap().unwrap();
            assert!(saved.replacement.is_some());
            assert!(!saved
                .rollout
                .iter()
                .any(|message| message == primary.last().unwrap() || fallback.contains(message)));
            client.ran(&[1, 2]).await;
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

fn preflight_world(
    summary: &'static str,
) -> (World, Arc<Semaphore>, mindcode_session::Conversation) {
    let gate = Arc::new(Semaphore::new(0));
    let summary_gate = gate.clone();
    let world = World::new("full_accept", None, move |index| match index {
        0 => Turn::SummaryAfter(summary_gate.clone(), summary),
        1 => Turn::Text("New task completed."),
        _ => panic!("unexpected request {index}"),
    });
    let models = json!({"providers":{"fake":{"protocol":"openai-chat","base_url":"http://localhost","models":[{"id":"m1","context_window":10000}]}}});
    fs::write(
        world.paths.config_dir.join("models.json"),
        models.to_string(),
    )
    .unwrap();
    let mut history = mindcode_session::Conversation::new("s1", &world.workspace);
    history.rollout = vec![
        Message::user("Describe the historical example."),
        Message::assistant("Historical note without a new decision. ".repeat(750)),
    ];
    mindcode_session::ConversationStore::new(world.paths.conversations())
        .save(&history)
        .unwrap();
    (world, gate, history)
}

#[tokio::test(flavor = "multi_thread")]
async fn new_task_input_waits_outside_automatic_compaction() {
    let (world, gate, history) = preflight_world("The historical example was completed.");
    let input = "Return only the new task answer. Do not use tools.";
    LocalSet::new()
        .run_until(async {
            let mut owner = world.start("s1");
            let mut client = tokio::select! {
                client = world.connect("s1", true) => client,
                ended = &mut owner => panic!("owner failed to start: {ended:?}"),
            };
            client.load("s1", &world.workspace).await.unwrap();
            let prompt = spawn_local(client.prompt(input));
            eventually("preflight compaction starts", || {
                !client.seen.compactions.borrow().is_empty()
            })
            .await;
            let before = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert!(before["task"].is_null());
            assert!(!prompt.is_finished());
            assert!(client.seen.runs.borrow().is_empty());
            assert_eq!(client.seen.compactions.borrow()[0]["trigger"], "automatic");
            let store = mindcode_session::ConversationStore::new(world.paths.conversations());
            assert_eq!(store.load("s1").unwrap().unwrap().rollout, history.rollout);
            let (_, summary_request) = world.request(0);
            let source = in_context_compaction_source(&summary_request);
            assert!(source[0].content.starts_with("You are MindCode,"));
            let historical: Vec<_> = source
                .iter()
                .filter(|message| message.role != Role::System && message.control.is_none())
                .cloned()
                .collect();
            assert_eq!(historical, history.rollout);
            assert!(source
                .iter()
                .any(|message| message.control == Some(ControlKind::Skills)));
            assert!(!source.iter().any(|message| message.content == input));
            let competing = client.prompt("another task").await.unwrap_err();
            assert!(competing
                .to_string()
                .contains("another prompt is being answered"));
            gate.add_permits(1);
            assert_eq!(
                within(prompt).await.unwrap().unwrap().stop_reason,
                acp::StopReason::EndTurn
            );
            let after = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(after["task"]["status"], "COMPLETED");
            assert_eq!(after["compaction"]["state"], "finished");
            let (_, request) = world.request(1);
            assert_eq!(request[0].role, Role::System);
            assert!(request[0].content.starts_with("You are MindCode,"));
            assert_eq!(request[0], summary_request[0]);
            assert_skills_before_summary(&request);
            let summary_index = request
                .iter()
                .position(|message| message.control == Some(ControlKind::Summary))
                .unwrap();
            assert_eq!(
                request[summary_index].content,
                "[conversation summary]\nThe historical example was completed."
            );
            let input_index = request
                .iter()
                .position(|message| message.content == input)
                .unwrap();
            assert!(summary_index < input_index);
            assert_eq!(
                request
                    .iter()
                    .filter(|message| message.content == input)
                    .count(),
                1
            );
            assert!(!request
                .iter()
                .any(|message| message.content == history.rollout[1].content));
            assert!(summary_request
                .last()
                .unwrap()
                .content
                .contains("at most 1250 tokens"));
            let saved = store.load("s1").unwrap().unwrap();
            assert_eq!(
                saved.replacement.as_ref().unwrap().covered,
                history.rollout.len()
            );
            assert_eq!(
                saved
                    .rollout
                    .iter()
                    .filter(|message| message.content == input)
                    .count(),
                1
            );
            client.ran(&[1]).await;
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn automatic_compaction_rejects_empty_output_before_accepting_new_input() {
    let (world, gate, history) = preflight_world("");
    let input = "Return the requested JSON without using tools.";
    LocalSet::new()
        .run_until(async {
            let mut owner = world.start("s1");
            let mut client = tokio::select! {
                client = world.connect("s1", true) => client,
                ended = &mut owner => panic!("owner failed to start: {ended:?}"),
            };
            client.load("s1", &world.workspace).await.unwrap();
            let prompt = spawn_local(client.prompt(input));
            eventually("preflight compaction starts", || {
                !client.seen.compactions.borrow().is_empty()
            })
            .await;
            let before = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert!(before["task"].is_null());
            assert!(client.seen.runs.borrow().is_empty());
            gate.add_permits(1);
            let error = within(prompt).await.unwrap().unwrap_err().to_string();
            assert!(error.contains("input was not accepted"), "{error}");
            assert!(
                error.contains("the model returned an empty summary"),
                "{error}"
            );
            let after = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert!(after["task"].is_null());
            assert_eq!(after["compaction"]["state"], "failed");
            assert_eq!(
                after["compaction"]["reason"],
                "the model returned an empty summary"
            );
            assert!(client.seen.runs.borrow().is_empty());
            assert!(!client.seen.kinds().iter().any(|kind| kind == "tool_call"));
            assert_eq!(world.model.requests.lock().unwrap().len(), 1);
            assert_eq!(world.model.tools.lock().unwrap()[0].len(), 16);
            assert!(world.tools().iter().any(|name| name == "schedule_wakeup"));
            let (_, request) = world.request(0);
            let source = in_context_compaction_source(&request);
            let historical: Vec<_> = source
                .iter()
                .filter(|message| message.role != Role::System && message.control.is_none())
                .cloned()
                .collect();
            assert_eq!(historical, history.rollout);
            assert!(!source.iter().any(|message| message.content == input));
            let store = mindcode_session::ConversationStore::new(world.paths.conversations());
            let saved = store.load("s1").unwrap().unwrap();
            assert_eq!(saved.replacement, history.replacement);
            assert_eq!(saved.rollout, history.rollout);
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn preflight_compaction_can_be_cancelled_before_a_task_exists() {
    let (world, gate, history) = preflight_world("## Goal\nThe historical example was completed.");
    LocalSet::new()
        .run_until(async {
            let mut owner = world.start("s1");
            let mut client = tokio::select! {
                client = world.connect("s1", true) => client,
                ended = &mut owner => panic!("owner failed to start: {ended:?}"),
            };
            client.load("s1", &world.workspace).await.unwrap();
            let prompt = spawn_local(client.prompt("Start a new task after compaction."));
            eventually("preflight compaction starts", || {
                !client.seen.compactions.borrow().is_empty()
            })
            .await;
            client
                .conn
                .cancel(acp::CancelNotification::new("s1"))
                .await
                .unwrap();
            let error = within(prompt).await.unwrap().unwrap_err().to_string();
            assert!(error.contains("input was not accepted"), "{error}");
            assert!(error.contains("cancelled"), "{error}");
            gate.add_permits(1);
            let after = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert!(after["task"].is_null());
            assert_eq!(after["compaction"]["state"], "cancelled");
            assert!(client.seen.runs.borrow().is_empty());
            assert_eq!(world.model.requests.lock().unwrap().len(), 1);
            let saved = mindcode_session::ConversationStore::new(world.paths.conversations())
                .load("s1")
                .unwrap()
                .unwrap();
            assert_eq!(saved.replacement, history.replacement);
            assert_eq!(saved.rollout, history.rollout);
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_compaction_rejects_incomplete_output_and_keeps_the_previous_replacement() {
    let gate = Arc::new(Semaphore::new(2));
    let world = World::new("full_accept", None, move |index| match index {
        0 | 2 => Turn::Text("Done."),
        1 => Turn::SummaryAfter(gate.clone(), "## Goal\nThe first example is complete."),
        3 => Turn::IncompleteSummary("The second example was"),
        _ => panic!("a rejected compaction must not continue: request {index}"),
    });
    LocalSet::new()
        .run_until(async {
            let mut owner = world.start("s1");
            let mut client = tokio::select! {
                client = world.connect("s1", true) => client,
                ended = &mut owner => panic!("owner failed to start: {ended:?}"),
            };
            client.create(&world.workspace).await;
            assert_eq!(
                client.turn(&"first example ".repeat(1000)).await,
                acp::StopReason::EndTurn
            );
            client
                .ext(ext::COMPACT, json!({"sessionId":"s1"}))
                .await
                .unwrap();
            assert_eq!(
                client.turn(&"second example ".repeat(1000)).await,
                acp::StopReason::EndTurn
            );
            let before = client.ext(ext::STATUS, json!({})).await.unwrap();
            let store = mindcode_session::ConversationStore::new(world.paths.conversations());
            let saved_before = store.load("s1").unwrap().unwrap();
            assert!(saved_before.replacement.is_some());
            let rejected = client
                .ext(ext::COMPACT, json!({"sessionId":"s1"}))
                .await
                .unwrap_err();
            assert!(rejected
                .to_string()
                .contains("the compaction response did not finish normally"));
            let after = client.ext(ext::STATUS, json!({})).await.unwrap();
            assert_eq!(after["task"], before["task"]);
            assert_eq!(after["compaction"]["state"], "failed");
            let saved_after = store.load("s1").unwrap().unwrap();
            assert_eq!(saved_after.replacement, saved_before.replacement);
            assert_eq!(saved_after.rollout, saved_before.rollout);
            assert_eq!(world.model.requests.lock().unwrap().len(), 4);
            assert!(!client.seen.kinds().iter().any(|kind| kind == "tool_call"));
            client.ran(&[1, 1]).await;
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

fn heartbeat_state(world: &World, session: &str, next: u64) -> PathBuf {
    let dir = world.paths.data_dir.join("heartbeat");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{session}.json"));
    let state = ext::HeartbeatStatus {
        enabled: true,
        next_wake_at: Some(next),
        reason: "Check the authorized training log".into(),
        ..Default::default()
    };
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn session_stop_waits_for_processes_and_acknowledgement_before_releasing_the_owner() {
    const SESSION: &str = "stop-running";
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call(
            "command",
            json!({
                "command":"trap '' TERM; printf '%s\\n' \"$$\" > stubborn.pid; while :; do sleep 1; done",
                "mode":"session", "yield_time_ms":10,
            }),
        ),
        _ => Turn::Hang,
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start(SESSION);
            let mut client = world.connect(SESSION, true).await;
            client.create(&world.workspace).await;
            client.set("heartbeat", "on").await.unwrap();
            let prompt = spawn_local(client.prompt("Keep this managed process running."));
            eventually("managed command returned and the model is running", || {
                world.model.requests.lock().unwrap().len() == 2
                    && world.file("stubborn.pid").is_some()
            })
            .await;
            let pid = world.file("stubborn.pid").unwrap();
            client
                .conn
                .cancel(acp::CancelNotification::new(SESSION))
                .await
                .unwrap();
            assert_eq!(
                within(prompt).await.unwrap().unwrap().stop_reason,
                acp::StopReason::Cancelled
            );
            assert_eq!(
                client
                    .ext(ext::HEARTBEAT, json!({"sessionId":SESSION}))
                    .await
                    .unwrap()["enabled"],
                true
            );
            assert!(
                std::process::Command::new("kill")
                    .args(["-0", pid.trim()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .unwrap()
                    .success(),
                "task cancellation must leave the managed background process alive"
            );
            let prompt = spawn_local(client.prompt("Continue the authorized work."));
            eventually("a new task is running after cancellation", || {
                world.model.requests.lock().unwrap().len() == 3
            })
            .await;
            let maintenance = world.connect(SESSION, false).await;
            // The maintenance extension does not require loading or replaying history.
            let stopping = spawn_local(async move {
                let reply = maintenance
                    .ext(ext::SESSION_STOP, json!({"sessionId": SESSION}))
                    .await;
                (maintenance, reply)
            });
            let heartbeat = world
                .paths
                .data_dir
                .join(format!("heartbeat/{SESSION}.json"));
            eventually(
                "heartbeat is durably disabled during process shutdown",
                || {
                    serde_json::from_slice::<Value>(&fs::read(&heartbeat).unwrap()).unwrap()
                        ["enabled"]
                        == false
                },
            )
            .await;
            for result in [
                client.set("heartbeat", "on").await,
                client.set("model", "fake/m2").await,
                client
                    .ext(ext::HEARTBEAT, json!({"sessionId":SESSION,"enabled":true}))
                    .await,
                client
                    .ext(
                        ext::STEER,
                        json!({"sessionId":SESSION,"taskId":"old","runNumber":1,"text":"continue"}),
                    )
                    .await,
                client.ext(ext::COMPACT, json!({"sessionId":SESSION})).await,
            ] {
                assert!(result.unwrap_err().to_string().contains("stopping"));
            }
            assert!(client
                .prompt("start new work")
                .await
                .unwrap_err()
                .to_string()
                .contains("stopping"));
            let (maintenance, response) = within(stopping).await.unwrap();
            assert_eq!(response.unwrap(), json!({"stopped": true}));
            let alive = std::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(!alive.success(), "SIGTERM-ignoring process survived stop");
            assert!(
                !owner.is_finished(),
                "owner must keep the ACK connection alive"
            );
            assert!(world.paths.run().join(format!("{SESSION}.lock")).exists());
            maintenance.close();
            within(owner).await.unwrap().unwrap();
            assert!(UnixStream::connect(world.socket(SESSION)).await.is_err());
            assert!(!world.paths.run().join(format!("{SESSION}.lock")).exists());
            let stored: Value = serde_json::from_slice(
                &fs::read(world.paths.conversations().join(format!("{SESSION}.json"))).unwrap(),
            )
            .unwrap();
            assert!(stored
                .to_string()
                .contains("Keep this managed process running."));
            let heartbeat: Value = serde_json::from_slice(&fs::read(heartbeat).unwrap()).unwrap();
            assert_eq!(heartbeat["enabled"], false);
            assert_eq!(heartbeat["running"], false);
            assert!(heartbeat["nextWakeAt"].is_null());
            let _ = within(prompt).await.unwrap();
            client.close();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_stop_cancels_manual_compaction_and_retains_the_conversation() {
    const SESSION: &str = "stop-compaction";
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Text("Saved answer."),
        _ => Turn::Hang,
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start(SESSION);
            let mut client = world.connect(SESSION, true).await;
            client.create(&world.workspace).await;
            client.turn(&"Keep this history. ".repeat(200)).await;
            let conn = client.conn.clone();
            let compacting = spawn_local(async move {
                conn.ext_method(acp::ExtRequest::new(
                    ext::COMPACT,
                    serde_json::value::to_raw_value(&json!({"sessionId": SESSION}))
                        .unwrap()
                        .into(),
                ))
                .await
            });
            eventually("manual compaction reaches the model", || {
                world.model.requests.lock().unwrap().len() == 2
            })
            .await;
            let response = mindcode_acp::call(
                world.stream(SESSION).await,
                &format!("_{}", ext::SESSION_STOP),
                json!({"sessionId": SESSION}),
            )
            .await
            .unwrap();
            assert_eq!(response, json!({"stopped": true}));
            within(owner).await.unwrap().unwrap();
            assert!(within(compacting).await.unwrap().is_err());
            assert!(world.log(SESSION).contains("cancelled"));
            let history =
                fs::read_to_string(world.paths.conversations().join(format!("{SESSION}.json")))
                    .unwrap();
            assert!(history.contains("Saved answer."));
            client.close();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_stop_closes_children_even_when_its_requester_disconnects() {
    use tokio::io::AsyncWriteExt as _;
    const SESSION: &str = "stop-children";
    let world = World::scripted("full_accept", None, |_, messages| {
        if is_child(messages)
            || messages
                .iter()
                .any(|message| !message.tool_calls.is_empty())
        {
            Turn::Hang
        } else {
            Turn::Call("spawn_agent", json!({"task":"Keep working until stopped"}))
        }
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start(SESSION);
            let mut client = world.connect(SESSION, true).await;
            client.create(&world.workspace).await;
            let prompt = spawn_local(client.prompt("Delegate work."));
            eventually("both agents are running", || {
                world.model.requests.lock().unwrap().len() == 3
            }).await;
            let mut stream = world.stream(SESSION).await;
            let mut request = json!({"jsonrpc":"2.0","id":1,"method":format!("_{}", ext::SESSION_STOP),"params":{"sessionId":SESSION}}).to_string();
            request.push('\n');
            stream.write_all(request.as_bytes()).await.unwrap();
            drop(stream);
            within(owner).await.unwrap().unwrap();
            let log = world.log(SESSION);
            assert!(log.lines().any(|line| line.contains("agent_task") && line.contains("CANCELLED")), "{log}");
            assert!(!world.socket(SESSION).exists());
            let _ = within(prompt).await.unwrap();
            client.close();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_stop_reports_save_failure_and_allows_a_durable_retry() {
    const SESSION: &str = "stop-save-failure";
    let world = World::new("full_accept", None, |_| Turn::Hang);
    LocalSet::new()
        .run_until(async {
            let owner = world.start(SESSION);
            let mut client = world.connect(SESSION, true).await;
            client.create(&world.workspace).await;
            let prompt = spawn_local(client.prompt("Keep the latest input through shutdown."));
            let path = world.paths.conversations().join(format!("{SESSION}.json"));
            eventually("the active task has saved its initial history", || {
                path.exists() && world.model.requests.lock().unwrap().len() == 1
            })
            .await;
            let previous = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            let error = mindcode_acp::call(
                world.stream(SESSION).await,
                &format!("_{}", ext::SESSION_STOP),
                json!({"sessionId":SESSION}),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("save"), "{error}");
            assert!(!owner.is_finished());
            assert!(client
                .prompt("new input")
                .await
                .unwrap_err()
                .to_string()
                .contains("stopping"));
            eventually("save failure remains in the diagnostic log", || {
                world.log(SESSION).contains("save_failed")
            })
            .await;
            fs::remove_dir(&path).unwrap();
            fs::write(&path, previous).unwrap();
            let response = mindcode_acp::call(
                world.stream(SESSION).await,
                &format!("_{}", ext::SESSION_STOP),
                json!({"sessionId":SESSION}),
            )
            .await
            .unwrap();
            assert_eq!(response, json!({"stopped": true}));
            within(owner).await.unwrap().unwrap();
            let saved = fs::read_to_string(path).unwrap();
            assert!(saved.contains("Keep the latest input through shutdown."));
            let _ = within(prompt).await.unwrap();
            client.close();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeat_is_default_off_and_enabled_owner_outlives_clients_until_disabled() {
    let world = World::new("full_accept", None, |_| Turn::Text("unexpected"));
    LocalSet::new()
        .run_until(async {
            let owner = world.start("hb-state");
            let mut client = world.connect("hb-state", true).await;
            client.create(&world.workspace).await;
            let status = client
                .ext(ext::HEARTBEAT, json!({"sessionId":"hb-state"}))
                .await
                .unwrap();
            assert_eq!(status["enabled"], false);
            assert!(status["nextWakeAt"].is_null());
            assert!(client
                .ext(ext::HEARTBEAT, json!({"sessionId":"other","enabled":true}))
                .await
                .is_err());
            let status = client
                .ext(
                    ext::HEARTBEAT,
                    json!({"sessionId":"hb-state","enabled":true}),
                )
                .await
                .unwrap();
            assert_eq!(status["enabled"], true);
            assert!(status["nextWakeAt"].as_u64().is_some());
            client.close();
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert!(!owner.is_finished());
            assert!(world.model.requests.lock().unwrap().is_empty());
            let mut client = world.connect("hb-state", true).await;
            client.create(&world.workspace).await;
            let status = client
                .ext(
                    ext::HEARTBEAT,
                    json!({"sessionId":"hb-state","enabled":false}),
                )
                .await
                .unwrap();
            assert_eq!(status["enabled"], false);
            assert!(status["nextWakeAt"].is_null());
            client.close();
            within(owner).await.unwrap().unwrap();
            let owner = world.start("hb-state");
            let mut client = world.connect("hb-state", true).await;
            client.create(&world.workspace).await;
            assert_eq!(
                client
                    .ext(ext::HEARTBEAT, json!({"sessionId":"hb-state"}))
                    .await
                    .unwrap()["enabled"],
                false
            );
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeat_tool_enables_and_reserves_from_a_user_task() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call(
            "schedule_wakeup",
            json!({"enabled":true,"delay_minutes":2,"reason":"Check the requested weather"}),
        ),
        1 => Turn::Text("Weather check scheduled."),
        _ => panic!("no timer is due during this test"),
    });
    LocalSet::new()
        .run_until(async {
            let owner = world.start("hb-enable-tool");
            let mut client = world.connect("hb-enable-tool", true).await;
            client.create(&world.workspace).await;
            assert_eq!(
                client
                    .ext(ext::HEARTBEAT, json!({"sessionId":"hb-enable-tool"}))
                    .await
                    .unwrap()["enabled"],
                false
            );
            assert_eq!(
                client
                    .turn("Enable heartbeat and check the weather in two minutes.")
                    .await,
                acp::StopReason::EndTurn
            );
            let status = client
                .ext(ext::HEARTBEAT, json!({"sessionId":"hb-enable-tool"}))
                .await
                .unwrap();
            assert_eq!(status["enabled"], true);
            assert_eq!(status["reason"], "Check the requested weather");
            assert!(status["nextWakeAt"].as_u64().is_some());
            assert_eq!(status["running"], false);
            assert_eq!(status["recent"], json!([]));
            let (_, messages) = world.request(1);
            let result = messages.iter().find(|m| m.role == Role::Tool).unwrap();
            let result: Value = serde_json::from_str(&result.content).unwrap();
            assert_eq!(result["ok"], true);
            assert_eq!(result["result"], status);
            let saved: Value = serde_json::from_slice(
                &fs::read(world.paths.data_dir.join("heartbeat/hb-enable-tool.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(saved, status);
            client
                .says("agent_message_chunk", "Weather check scheduled.")
                .await;
            client
                .ext(
                    ext::HEARTBEAT,
                    json!({"sessionId":"hb-enable-tool","enabled":false}),
                )
                .await
                .unwrap();
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeat_tool_stops_wakeups_without_cancelling_the_final_reply() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call("schedule_wakeup", json!({"enabled":false})),
        1 => Turn::Text("Last check complete. Timer stopped."),
        _ => panic!("a disabled heartbeat must not call the model again"),
    });
    let path = heartbeat_state(&world, "hb-stop-tool", 0);
    LocalSet::new()
        .run_until(async {
            let owner = world.start("hb-stop-tool");
            within(owner).await.unwrap().unwrap();
            let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved["enabled"], false);
            assert!(saved["nextWakeAt"].is_null());
            assert_eq!(saved["reason"], "");
            assert_eq!(saved["running"], false);
            assert_eq!(saved["recent"].as_array().unwrap().len(), 1);
            assert_eq!(saved["recent"][0]["outcome"], "completed");
            assert!(saved["recent"][0]["finishedAt"].as_u64().is_some());
            let (_, messages) = world.request(1);
            let result = messages.iter().find(|m| m.role == Role::Tool).unwrap();
            let result: Value = serde_json::from_str(&result.content).unwrap();
            assert_eq!(result["ok"], true);
            assert_eq!(result["result"]["enabled"], false);
            assert_eq!(result["result"]["running"], true);
            assert!(result["result"]["nextWakeAt"].is_null());

            let owner = spawn_local(serve(Options {
                resume: true,
                ..world.options("hb-stop-tool")
            }));
            let mut client = world.connect("hb-stop-tool", true).await;
            client.load("hb-stop-tool", &world.workspace).await.unwrap();
            client
                .says("agent_message_chunk", "Last check complete. Timer stopped.")
                .await;
            let restored = client
                .ext(ext::HEARTBEAT, json!({"sessionId":"hb-stop-tool"}))
                .await
                .unwrap();
            assert_eq!(restored, saved);
            assert_eq!(world.model.requests.lock().unwrap().len(), 2);
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeat_wakes_without_a_client_and_keeps_the_agents_next_reservation() {
    let world = World::new("full_accept", None, |index| match index {
        0 => Turn::Call(
            "schedule_wakeup",
            json!({"delay_minutes":2,"reason":"Inspect the next epoch"}),
        ),
        _ => Turn::Text("Epoch 1 completed."),
    });
    let path = heartbeat_state(&world, "hb-auto", 0);
    LocalSet::new()
        .run_until(async {
            let owner = world.start("hb-auto");
            eventually("heartbeat completes without a client", || {
                fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .is_some_and(|s| s["recent"][0]["outcome"] == "completed")
            })
            .await;
            assert!(!owner.is_finished());
            let state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(state["reason"], "Inspect the next epoch");
            assert_eq!(state["recent"].as_array().unwrap().len(), 1);
            eventually("heartbeat result reaches the diagnostic log", || {
                world.log("hb-auto").contains("heartbeat_finished")
            })
            .await;
            let log = world.log("hb-auto");
            assert!(log.contains("heartbeat_started"));
            assert!(log.contains("\"outcome\":\"completed\""));
            assert_eq!(world.model.requests.lock().unwrap().len(), 2);
            let request = world.request(0);
            let event = request
                .1
                .iter()
                .find(|m| {
                    serde_json::from_str::<Value>(&m.content)
                        .is_ok_and(|notice| notice["type"] == "wakeup")
                })
                .expect("timer event reaches the model");
            assert_eq!(event.control, Some(mindcode_core::ControlKind::Inbox));
            let notice: Value = serde_json::from_str(&event.content).unwrap();
            assert_eq!(notice["source"], "timer");
            assert_eq!(notice["scheduled_at"], 0);
            assert!(!request
                .1
                .iter()
                .any(|m| m.content.contains("[session heartbeat]")));
            assert!(!request
                .1
                .iter()
                .any(|m| m.content.contains("Read durable progress notes")));
            let mut client = world.connect("hb-auto", true).await;
            client.load("hb-auto", &world.workspace).await.unwrap();
            client
                .says("agent_message_chunk", "Epoch 1 completed.")
                .await;
            client
                .ext(
                    ext::HEARTBEAT,
                    json!({"sessionId":"hb-auto","enabled":false}),
                )
                .await
                .unwrap();
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn default_heartbeat_can_finish_quietly_without_losing_its_history() {
    const SESSION: &str = "hb-quiet";
    const QUIET: &str = "Checked the session; nothing needs reporting.";
    const VISIBLE: &str = "Here is the requested update.";
    let gate = Arc::new(Semaphore::new(0));
    let held = gate.clone();
    let world = World::new("full_accept", None, move |index| match index {
        0 => Turn::CallAfter(held.clone(), "complete_silently", json!({"summary": QUIET})),
        _ => Turn::Text(VISIBLE),
    });
    let path = heartbeat_state(&world, SESSION, 0);
    let mut state: ext::HeartbeatStatus =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state.reason.clear();
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    LocalSet::new()
        .run_until(async {
            let owner = world.start(SESSION);
            let mut client = world.connect(SESSION, true).await;
            client.create(&world.workspace).await;
            eventually("default heartbeat reaches the model", || {
                world.model.requests.lock().unwrap().len() == 1
            })
            .await;
            assert!(world.tools().contains(&"complete_silently".into()));
            gate.add_permits(1);
            eventually("quiet heartbeat completes", || {
                serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap()["recent"][0]
                    ["outcome"]
                    == "completed"
            })
            .await;
            let state: ext::HeartbeatStatus =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert!(state.enabled && state.next_wake_at.is_some());
            assert!(state.recent[0].reason.is_empty());
            client
                .ext(ext::HEARTBEAT, json!({"sessionId":SESSION,"enabled":false}))
                .await
                .unwrap();

            assert_eq!(
                client.turn("Give me an update.").await,
                acp::StopReason::EndTurn
            );
            client.says("agent_message_chunk", VISIBLE).await;
            assert!(!world.tools().contains(&"complete_silently".into()));
            assert!(!client
                .seen
                .updates
                .borrow()
                .iter()
                .any(|update| { update.to_string().contains(QUIET) }));
            client.close();
            within(owner).await.unwrap().unwrap();

            let saved = mindcode_session::ConversationStore::new(world.paths.conversations())
                .load(SESSION)
                .unwrap()
                .unwrap();
            assert!(saved.rollout.iter().any(|message| {
                message.role == Role::Assistant
                    && message.control == Some(ControlKind::HeartbeatQuiet)
                    && message.content == QUIET
            }));
            let trace: Vec<_> = fs::read_dir(world.paths.traces())
                .unwrap()
                .flat_map(|entry| mindcode_trace::replay(&entry.unwrap().path()).unwrap())
                .collect();
            assert!(trace.iter().any(|event| matches!(
                &event.kind,
                mindcode_core::EventKind::MessageAppended { message }
                    if message.control == Some(ControlKind::HeartbeatQuiet)
                        && message.content == QUIET
            )));
            assert!(world.log(SESSION).lines().any(|line| {
                let entry: Value = serde_json::from_str(line).unwrap();
                entry["kind"] == "decision_created" && entry["decision"] == "complete_silently"
            }));

            let restored = spawn_local(serve(Options {
                resume: true,
                ..world.options(SESSION)
            }));
            let mut client = world.connect(SESSION, true).await;
            client.load(SESSION, &world.workspace).await.unwrap();
            client.says("agent_message_chunk", VISIBLE).await;
            assert!(!client
                .seen
                .updates
                .borrow()
                .iter()
                .any(|update| { update.to_string().contains(QUIET) }));
            client.close();
            within(restored).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeat_defers_while_user_task_runs_and_can_be_disabled_without_cancelling_it() {
    let gate = Arc::new(Semaphore::new(0));
    let world = World::new("full_accept", Some(gate.clone()), |_| {
        Turn::Text("User task done.")
    });
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    heartbeat_state(&world, "hb-busy", now + 2);
    LocalSet::new()
        .run_until(async {
            let owner = world.start("hb-busy");
            let mut client = world.connect("hb-busy", true).await;
            client.create(&world.workspace).await;
            let prompt = spawn_local(client.prompt("Run the user task"));
            eventually("user task starts", || {
                !world.model.requests.lock().unwrap().is_empty()
            })
            .await;
            tokio::time::sleep(Duration::from_millis(3100)).await;
            let status = client
                .ext(ext::HEARTBEAT, json!({"sessionId":"hb-busy"}))
                .await
                .unwrap();
            assert!(status["recent"].as_array().unwrap().is_empty());
            assert_eq!(world.model.requests.lock().unwrap().len(), 1);
            client
                .ext(
                    ext::HEARTBEAT,
                    json!({"sessionId":"hb-busy","enabled":false}),
                )
                .await
                .unwrap();
            assert!(!prompt.is_finished());
            gate.add_permits(1);
            assert_eq!(
                within(prompt).await.unwrap().unwrap().stop_reason,
                acp::StopReason::EndTurn
            );
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeat_announces_an_automatic_run_and_off_preserves_its_result() {
    let gate = Arc::new(Semaphore::new(0));
    let world = World::new("full_accept", Some(gate.clone()), |_| {
        Turn::Text("Epoch checked.")
    });
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let path = heartbeat_state(&world, "hb-follow", now + 1);
    LocalSet::new()
        .run_until(async {
            let owner = world.start("hb-follow");
            let mut client = world.connect("hb-follow", true).await;
            client.create(&world.workspace).await;
            eventually("scheduled run announced", || {
                !client.seen.runs.borrow().is_empty()
            })
            .await;
            assert_eq!(client.seen.runs.borrow()[0]["automatic"], true);
            eventually("scheduled run reaches the model", || {
                world.model.requests.lock().unwrap().len() == 1
            })
            .await;
            let status = client
                .ext(
                    ext::HEARTBEAT,
                    json!({"sessionId":"hb-follow","enabled":false}),
                )
                .await
                .unwrap();
            assert_eq!(status["running"], true);
            assert_eq!(status["enabled"], false);
            gate.add_permits(1);
            eventually("disabled heartbeat still records completion", || {
                serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap()["recent"][0]
                    ["outcome"]
                    == "completed"
            })
            .await;
            client.says("agent_message_chunk", "Epoch checked.").await;
            let status = client
                .ext(ext::HEARTBEAT, json!({"sessionId":"hb-follow"}))
                .await
                .unwrap();
            assert!(status["nextWakeAt"].is_null());
            assert_eq!(status["running"], false);
            client.close();
            within(owner).await.unwrap().unwrap();
        })
        .await;
}
