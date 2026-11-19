//! `mindcode acp`: one ACP connection on stdio, fanned out to the owners of
//! the sessions it uses. Frames are routed by `sessionId` and otherwise passed
//! through untouched.

use crate::ext::initialize_result;
use crate::owner::new_session_id;
use agent_client_protocol as acp;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

/// The request the bridge sends to every owner on the client's behalf.
const HANDSHAKE_ID: &str = "mindcode-bridge-initialize";

enum Incoming {
    Client(Value),
    Malformed,
    ClientClosed,
    Owner(String, Value),
    OwnerClosed(String),
    Listed(Value, acp::Result<acp::ListSessionsResponse>),
    Authenticated(Value, Result<Value, String>),
}

struct Link {
    writer: OwnedWriteHalf,
    /// Client requests this owner has not answered yet.
    unanswered: HashSet<String>,
}

fn reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn failure(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn read_frames<R>(
    input: R,
    events: mpsc::UnboundedSender<Incoming>,
    frame: impl Fn(Value) -> Incoming + Send + 'static,
    malformed: Option<fn() -> Incoming>,
    closed: Incoming,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(input).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let event = match (serde_json::from_str::<Value>(&line), malformed) {
                (Ok(value), _) => frame(value),
                (Err(_), Some(malformed)) => malformed(),
                (Err(_), None) => continue,
            };
            if events.send(event).is_err() {
                return;
            }
        }
        let _ = events.send(closed);
    });
}

struct Bridge<W, C, L> {
    output: W,
    connect: C,
    list: L,
    events: mpsc::UnboundedSender<Incoming>,
    links: HashMap<String, Link>,
    /// What the client sent with `initialize`, repeated to every owner.
    handshake: Value,
    /// Requests of owners, renumbered so that two owners cannot collide.
    asked: HashMap<u64, (String, Value)>,
    next: u64,
    auth: Option<Arc<crate::auth::AuthService>>,
    workers: tokio::task::JoinSet<()>,
}

impl<W, C, F, L, LF> Bridge<W, C, L>
where
    W: AsyncWrite + Unpin,
    C: Fn(String, PathBuf, bool) -> F,
    F: Future<Output = Result<UnixStream, String>>,
    L: Fn(acp::ListSessionsRequest) -> LF,
    LF: Future<Output = acp::Result<acp::ListSessionsResponse>> + Send + 'static,
{
    async fn send_client(&mut self, frame: &Value) -> io::Result<()> {
        self.output
            .write_all(format!("{frame}\n").as_bytes())
            .await?;
        self.output.flush().await
    }

    async fn send_owner(&mut self, session: &str, frame: &Value) {
        if let Some(link) = self.links.get_mut(session) {
            // A broken link is reported by its reader.
            let _ = link.writer.write_all(format!("{frame}\n").as_bytes()).await;
        }
    }

    async fn link(&mut self, session: &str, cwd: PathBuf, resume: bool) -> Result<(), String> {
        if self.links.contains_key(session) {
            return Ok(());
        }
        let stream = (self.connect)(session.to_string(), cwd, resume).await?;
        let (read, writer) = stream.into_split();
        let (id, closed) = (session.to_string(), session.to_string());
        read_frames(
            read,
            self.events.clone(),
            move |frame| Incoming::Owner(id.clone(), frame),
            None,
            Incoming::OwnerClosed(closed),
        );
        self.links.insert(
            session.to_string(),
            Link {
                writer,
                unanswered: HashSet::new(),
            },
        );
        let handshake = json!({
            "jsonrpc": "2.0",
            "id": HANDSHAKE_ID,
            "method": "initialize",
            "params": self.handshake,
        });
        self.send_owner(session, &handshake).await;
        Ok(())
    }

    async fn request(&mut self, method: &str, id: Value, mut frame: Value) -> io::Result<()> {
        if let Some(auth) = &self.auth {
            if let Some(selection) = auth.take_selection(method, &frame["params"]).await {
                let Some(params) = frame["params"].as_object_mut() else {
                    return self
                        .send_client(&failure(&id, -32602, "invalid session parameters"))
                        .await;
                };
                let mut meta = params
                    .get("_meta")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut mindcode = meta
                    .get("mindcode")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                mindcode.insert("login".into(), serde_json::to_value(selection)?);
                meta.insert("mindcode".into(), Value::Object(mindcode));
                params.insert("_meta".into(), Value::Object(meta));
            }
        }
        let params = &frame["params"];
        let cwd = PathBuf::from(params["cwd"].as_str().unwrap_or("."));
        let session = match method {
            "initialize" => {
                self.handshake = params.clone();
                let mut result = initialize_result();
                if self.auth.is_some() {
                    result["_meta"]["mindcode"]["auth"] = json!(1);
                }
                return self.send_client(&reply(&id, result)).await;
            }
            "_mindcode/auth" if self.auth.is_some() => {
                let auth = self.auth.clone().expect("authentication service");
                let request = auth.prepare(params.clone());
                let events = self.events.clone();
                self.workers.spawn(async move {
                    let result = match request {
                        Ok(request) => auth.handle(request).await,
                        Err(message) => Err(message),
                    };
                    let _ = events.send(Incoming::Authenticated(id, result));
                });
                return Ok(());
            }
            "session/list" => {
                let request = match serde_json::from_value(params.clone()) {
                    Ok(request) => request,
                    Err(error) => {
                        return self
                            .send_client(&failure(&id, -32602, &error.to_string()))
                            .await
                    }
                };
                let list = (self.list)(request);
                let events = self.events.clone();
                tokio::spawn(async move {
                    let _ = events.send(Incoming::Listed(id, list.await));
                });
                return Ok(());
            }
            "session/new" => {
                let session = new_session_id();
                if let Err(error) = self.link(&session, cwd, false).await {
                    return self.send_client(&failure(&id, -32603, &error)).await;
                }
                session
            }
            _ => match params["sessionId"].as_str() {
                None => {
                    let error = failure(&id, -32601, "method not found");
                    return self.send_client(&error).await;
                }
                Some(session) if method == "session/load" => {
                    if let Err(error) = self.link(session, cwd, true).await {
                        return self.send_client(&failure(&id, -32603, &error)).await;
                    }
                    session.to_string()
                }
                Some(session) if self.links.contains_key(session) => session.to_string(),
                Some(_) => {
                    let error = failure(&id, -32602, "unknown session");
                    return self.send_client(&error).await;
                }
            },
        };
        if let Some(link) = self.links.get_mut(&session) {
            link.unanswered.insert(id.to_string());
        }
        self.send_owner(&session, &frame).await;
        Ok(())
    }

    async fn client_frame(&mut self, mut frame: Value) -> io::Result<()> {
        let id = frame.get("id").filter(|id| !id.is_null()).cloned();
        let method = frame["method"].as_str().map(str::to_owned);
        match (method, id) {
            (Some(method), Some(id)) => self.request(&method, id, frame).await?,
            (Some(_), None) => {
                if let Some(session) = frame["params"]["sessionId"].as_str().map(str::to_owned) {
                    self.send_owner(&session, &frame).await;
                }
            }
            (None, Some(id)) => {
                // The answer to a request of an owner goes back under its own number.
                if let Some((session, original)) = id.as_u64().and_then(|n| self.asked.remove(&n)) {
                    frame["id"] = original;
                    self.send_owner(&session, &frame).await;
                }
            }
            (None, None) => {}
        }
        Ok(())
    }

    async fn owner_frame(&mut self, session: String, mut frame: Value) -> io::Result<()> {
        let id = frame.get("id").filter(|id| !id.is_null()).cloned();
        match (frame.get("method").is_some(), id) {
            (true, Some(id)) => {
                self.next += 1;
                self.asked.insert(self.next, (session, id));
                frame["id"] = json!(self.next);
            }
            (true, None) => {}
            (false, Some(id)) => {
                if id == HANDSHAKE_ID {
                    return Ok(());
                }
                if let Some(link) = self.links.get_mut(&session) {
                    link.unanswered.remove(&id.to_string());
                }
            }
            (false, None) => return Ok(()),
        }
        self.send_client(&frame).await
    }

    /// Requests an owner can no longer answer fail instead of hanging.
    async fn owner_closed(&mut self, session: &str) -> io::Result<()> {
        self.asked.retain(|_, (owner, _)| owner != session);
        let Some(link) = self.links.remove(session) else {
            return Ok(());
        };
        for id in link.unanswered {
            if let Ok(id) = serde_json::from_str::<Value>(&id) {
                let error = failure(&id, -32603, "the session owner went away");
                self.send_client(&error).await?;
            }
        }
        Ok(())
    }
}

/// Serves one client until it closes `input`. `connect` returns a connection
/// to the owner of a session, given its ID, its workspace and whether it has
/// to exist already.
pub async fn bridge<R, W, C, F, L, LF>(input: R, output: W, connect: C, list: L) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
    C: Fn(String, PathBuf, bool) -> F,
    F: Future<Output = Result<UnixStream, String>>,
    L: Fn(acp::ListSessionsRequest) -> LF,
    LF: Future<Output = acp::Result<acp::ListSessionsResponse>> + Send + 'static,
{
    serve_bridge(input, output, connect, list, None).await
}

/// Serves local login before any session owner exists.
pub async fn bridge_with_auth<R, W, C, F, L, LF>(
    input: R,
    output: W,
    connect: C,
    list: L,
    directory: PathBuf,
) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
    C: Fn(String, PathBuf, bool) -> F,
    F: Future<Output = Result<UnixStream, String>>,
    L: Fn(acp::ListSessionsRequest) -> LF,
    LF: Future<Output = acp::Result<acp::ListSessionsResponse>> + Send + 'static,
{
    let auth = crate::auth::AuthService::new(directory).map_err(io::Error::other)?;
    serve_bridge(input, output, connect, list, Some(Arc::new(auth))).await
}

async fn serve_bridge<R, W, C, F, L, LF>(
    input: R,
    output: W,
    connect: C,
    list: L,
    auth: Option<Arc<crate::auth::AuthService>>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
    C: Fn(String, PathBuf, bool) -> F,
    F: Future<Output = Result<UnixStream, String>>,
    L: Fn(acp::ListSessionsRequest) -> LF,
    LF: Future<Output = acp::Result<acp::ListSessionsResponse>> + Send + 'static,
{
    let (events, mut incoming) = mpsc::unbounded_channel();
    read_frames(
        input,
        events.clone(),
        Incoming::Client,
        Some(|| Incoming::Malformed),
        Incoming::ClientClosed,
    );
    let mut bridge = Bridge {
        output,
        connect,
        list,
        events,
        links: HashMap::new(),
        handshake: json!({"protocolVersion": 1}),
        asked: HashMap::new(),
        next: 0,
        auth,
        workers: tokio::task::JoinSet::new(),
    };
    while let Some(event) = incoming.recv().await {
        while bridge.workers.try_join_next().is_some() {}
        match event {
            Incoming::Client(frame) => bridge.client_frame(frame).await?,
            Incoming::Malformed => {
                let error = failure(&Value::Null, -32700, "parse error");
                bridge.send_client(&error).await?
            }
            Incoming::ClientClosed => break,
            Incoming::Owner(session, frame) => bridge.owner_frame(session, frame).await?,
            Incoming::OwnerClosed(session) => bridge.owner_closed(&session).await?,
            Incoming::Listed(id, result) => {
                let response = match result {
                    Ok(response) => reply(&id, serde_json::to_value(response)?),
                    Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
                };
                bridge.send_client(&response).await?;
            }
            Incoming::Authenticated(id, result) => {
                let response = match result {
                    Ok(result) => reply(&id, result),
                    Err(message) => failure(&id, -32602, &message),
                };
                bridge.send_client(&response).await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{duplex, DuplexStream, Lines};

    /// Speaks just enough of the protocol to show where frames end up.
    async fn owner(session: String, stream: UnixStream) {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut prompt = Value::Null;
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&line).unwrap();
            let answer = match frame["method"].as_str() {
                Some("initialize") => reply(&frame["id"], frame["params"].clone()),
                Some("session/new" | "session/load") => {
                    reply(&frame["id"], json!({"sessionId": session}))
                }
                Some("session/prompt") => {
                    prompt = frame["id"].clone();
                    json!({"jsonrpc": "2.0", "id": 0, "method": "session/request_permission",
                        "params": {"sessionId": session}})
                }
                Some("session/cancel") => json!({"jsonrpc": "2.0", "method": "session/update",
                    "params": {"sessionId": session, "cancelled": true}}),
                Some("crash") => return,
                // The client's answer to the permission request ends the prompt.
                None => reply(
                    &prompt,
                    json!({"granted": frame["result"], "under": frame["id"]}),
                ),
                Some(other) => panic!("unexpected {other}"),
            };
            write
                .write_all(format!("{answer}\n").as_bytes())
                .await
                .unwrap();
        }
    }

    struct Client {
        input: DuplexStream,
        output: Lines<BufReader<DuplexStream>>,
    }

    impl Client {
        fn start() -> Self {
            let (input, bridge_input) = duplex(1 << 16);
            let (bridge_output, output) = duplex(1 << 16);
            tokio::spawn(bridge(
                bridge_input,
                bridge_output,
                |session, _cwd, resume| async move {
                    if resume && session == "missing" {
                        return Err("session missing not found".to_string());
                    }
                    let (near, far) = UnixStream::pair().unwrap();
                    tokio::spawn(owner(session, far));
                    Ok(near)
                },
                |_| async { Ok(acp::ListSessionsResponse::new(Vec::new())) },
            ));
            Self {
                input,
                output: BufReader::new(output).lines(),
            }
        }

        async fn send(&mut self, frame: Value) {
            self.input
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }

        async fn next(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(10), self.output.next_line())
                .await
                .expect("the bridge went quiet")
                .unwrap()
                .expect("the bridge closed");
            serde_json::from_str(&line).unwrap()
        }

        async fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
                .await;
            self.next().await
        }
    }

    #[tokio::test]
    async fn login_and_catalog_status_work_before_any_owner_exists() {
        let directory = std::env::temp_dir().join(format!("mindcode-login-{}", new_session_id()));
        std::fs::create_dir_all(&directory).unwrap();
        // Credentials from the replaced dynamic-registration flow must still
        // allow the client to open /login and connect a Codex account.
        std::fs::write(
            directory.join("auth.json"),
            r#"{"openai":{"oauth":{"registration_id":"old-registration"}}}"#,
        )
        .unwrap();
        let (input, bridge_input) = duplex(1 << 16);
        let (bridge_output, output) = duplex(1 << 16);
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = started.clone();
        let task = tokio::spawn(bridge_with_auth(
            bridge_input,
            bridge_output,
            move |_, _, _| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Err("login must not start an owner".into()))
            },
            |_| async { Ok(acp::ListSessionsResponse::new(Vec::new())) },
            directory.clone(),
        ));
        let mut client = Client {
            input,
            output: BufReader::new(output).lines(),
        };
        let initialized = client
            .call(0, "initialize", json!({"protocolVersion":1}))
            .await;
        assert_eq!(initialized["result"]["_meta"]["mindcode"]["auth"], 1);
        let auth = crate::ext::wire(crate::ext::AUTH);
        assert_eq!(
            client.call(1, &auth, json!({"action":"status"})).await["result"]["ready"],
            false
        );
        let methods = client.call(2, &auth, json!({"action":"methods"})).await;
        assert_eq!(
            methods["result"]["providers"][0]["methods"][1]["id"],
            "oauth"
        );
        let saved = client
            .call(
                3,
                &auth,
                json!({"action":"api_key","provider":"openai","key":"sk-test-secret"}),
            )
            .await;
        assert_eq!(saved["result"], json!({}));
        assert!(!saved.to_string().contains("sk-test-secret"));
        assert_eq!(
            client.call(4, &auth, json!({"action":"status"})).await["result"]["ready"],
            false
        );
        let malformed = client
            .call(5, &auth, json!({"action":{"key":"sk-test-secret"}}))
            .await;
        assert!(malformed.get("error").is_some());
        assert!(!malformed.to_string().contains("sk-test-secret"));
        let spec = mindcode_config::ProviderSpec {
            protocol: "openai-responses".into(),
            base_url: "https://api.openai.com/v1".into(),
            session_headers: Vec::new(),
            session_field: None,
            models: vec![mindcode_config::ModelSpec {
                id: "test-model".into(),
                name: "Test model".into(),
                reasoning: false,
                context_window: Some(32_000),
            }],
        };
        mindcode_config::save_provider(&directory, "openai", &spec).unwrap();
        let selected = client
            .call(
                6,
                &auth,
                json!({"action":"select","provider":"openai","model":"test-model"}),
            )
            .await;
        assert!(
            selected.get("error").is_some(),
            "selection requires a catalog loaded by this client"
        );
        assert_eq!(
            client.call(7, &auth, json!({"action":"status"})).await["result"]["ready"],
            true
        );
        assert_eq!(
            mindcode_config::Config::load(&directory)
                .unwrap()
                .resolve(None, None)
                .unwrap()
                .model
                .id,
            "test-model"
        );
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn history_can_be_listed_before_opening_any_session() {
        let mut client = Client::start();
        let initialized = client
            .call(0, "initialize", json!({"protocolVersion": 1}))
            .await;
        assert!(
            initialized["result"]["agentCapabilities"]["sessionCapabilities"]["list"].is_object()
        );
        let response = client
            .call(1, "session/list", json!({"cwd": "/workspace"}))
            .await;
        assert_eq!(response["result"], json!({"sessions": []}));
        let invalid = client.call(2, "session/list", json!({"cwd": 42})).await;
        assert_eq!(invalid["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn a_slow_history_list_does_not_block_other_requests() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (input, bridge_input) = duplex(1 << 16);
            let (bridge_output, output) = duplex(1 << 16);
            let ready = std::sync::Arc::new(tokio::sync::Notify::new());
            let release = ready.clone();
            tokio::spawn(bridge(bridge_input, bridge_output,
                |_, _, _| async { Err("no owner should start".into()) },
                move |_| {
                    let ready = ready.clone();
                    async move {
                        ready.notified().await;
                        Ok(acp::ListSessionsResponse::new(Vec::new()))
                    }
                },
            ));
            let mut client = Client { input, output: BufReader::new(output).lines() };
            client.send(json!({"jsonrpc":"2.0","id":1,"method":"session/list","params":{}})).await;
            client.send(json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":1}})).await;
            assert_eq!(client.next().await["id"], 2);
            release.notify_one();
            let listed = client.next().await;
            assert_eq!(listed["id"], 1);
            assert_eq!(listed["result"], json!({"sessions":[]}));
        }).await.expect("history listing blocked the bridge");
    }

    #[tokio::test]
    async fn frames_reach_the_owner_of_their_session() {
        let mut client = Client::start();
        let hello = client
            .call(1, "initialize", json!({"protocolVersion": 1}))
            .await;
        assert_eq!(hello["result"], initialize_result());

        let first = client.call(2, "session/new", json!({"cwd": "/w"})).await;
        let first = first["result"]["sessionId"].as_str().unwrap().to_string();
        let second = client
            .call(
                3,
                "session/load",
                json!({"sessionId": "stored", "cwd": "/w"}),
            )
            .await;
        assert_eq!(second["result"]["sessionId"], "stored");
        assert_ne!(first, "stored");

        // Both owners number their requests from zero; the client sees two.
        let mut asked = Vec::new();
        for (id, session) in [(4, first.as_str()), (5, "stored")] {
            let request = client
                .call(id, "session/prompt", json!({"sessionId": session}))
                .await;
            assert_eq!(request["method"], "session/request_permission");
            assert_eq!(request["params"]["sessionId"], session);
            asked.push(request["id"].clone());
        }
        assert_ne!(asked[0], asked[1]);
        client
            .send(json!({"jsonrpc": "2.0", "id": asked[1], "result": "yes"}))
            .await;
        let done = client.next().await;
        assert_eq!(
            (&done["id"], &done["result"]),
            (&json!(5), &json!({"granted": "yes", "under": 0}))
        );

        client
            .send(json!({"jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": first}}))
            .await;
        let update = client.next().await;
        assert_eq!(
            update["params"],
            json!({"sessionId": first, "cancelled": true})
        );
    }

    #[tokio::test]
    async fn what_cannot_be_routed_fails_at_once() {
        let mut client = Client::start();
        client.send(json!("not a frame")).await;
        client.input.write_all(b"{broken\n").await.unwrap();
        assert_eq!(client.next().await["error"]["code"], -32700);

        let unknown = client
            .call(1, "session/prompt", json!({"sessionId": "nowhere"}))
            .await;
        assert_eq!(unknown["error"]["message"], "unknown session");
        let missing = client
            .call(
                2,
                "session/load",
                json!({"sessionId": "missing", "cwd": "/w"}),
            )
            .await;
        assert_eq!(missing["error"]["message"], "session missing not found");
        let global = client.call(3, "session/unknown", json!({})).await;
        assert_eq!(global["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn a_lost_owner_fails_the_requests_it_still_owed() {
        let mut client = Client::start();
        client
            .call(1, "session/load", json!({"sessionId": "s", "cwd": "/w"}))
            .await;
        let lost = client.call(2, "crash", json!({"sessionId": "s"})).await;
        assert_eq!(
            (&lost["id"], &lost["error"]["message"]),
            (&json!(2), &json!("the session owner went away"))
        );
        // The session can be opened again afterwards.
        let again = client
            .call(3, "session/load", json!({"sessionId": "s", "cwd": "/w"}))
            .await;
        assert_eq!(again["result"]["sessionId"], "s");
    }
}
