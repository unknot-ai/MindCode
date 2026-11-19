//! JSON-RPC with one MCP server over its standard input and output, one
//! message per line.

use crate::ServerConfig;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::oneshot;

const PROTOCOL_VERSION: &str = "2025-06-18";

/// Why a request has no result.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The request never left: the server is gone.
    Disconnected,
    /// The request was sent and the server went away before it answered.
    Unanswered,
    /// The server answered with an error.
    Refused(String),
}

type Answer = Result<Value, String>;

#[derive(Default)]
struct Waiting {
    requests: HashMap<u64, oneshot::Sender<Answer>>,
    closed: bool,
}

/// Removes the waiting entry when a request finishes or is abandoned.
struct PendingRequest<'a> {
    waiting: &'a Mutex<Waiting>,
    id: u64,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.waiting.lock().unwrap().requests.remove(&self.id);
    }
}

type Writer = Arc<tokio::sync::Mutex<ChildStdin>>;

async fn send(writer: &Writer, message: &Value) -> std::io::Result<()> {
    let mut writer = writer.lock().await;
    writer.write_all(format!("{message}\n").as_bytes()).await?;
    writer.flush().await
}

/// Hands every response to whoever waits for it until the server closes its
/// output.
async fn read(output: ChildStdout, writer: Writer, waiting: Arc<Mutex<Waiting>>) {
    let mut lines = BufReader::new(output).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match (message.get("method"), message.get("id")) {
            (None, Some(id)) => {
                let waiter = id
                    .as_u64()
                    .and_then(|id| waiting.lock().unwrap().requests.remove(&id));
                if let Some(waiter) = waiter {
                    let answer = match message.get("error") {
                        Some(error) => Err(error["message"]
                            .as_str()
                            .unwrap_or("the request failed")
                            .to_string()),
                        None => Ok(message["result"].clone()),
                    };
                    // Nobody waits any more when the call was abandoned.
                    let _ = waiter.send(answer);
                }
            }
            // The client offers the server nothing but a sign of life.
            (Some(method), Some(id)) => {
                let reply = if method == "ping" {
                    json!({"id": id, "jsonrpc": "2.0", "result": {}})
                } else {
                    json!({"id": id, "jsonrpc": "2.0",
                        "error": {"code": -32601, "message": "method not found"}})
                };
                if send(&writer, &reply).await.is_err() {
                    break;
                }
            }
            _ => {}
        }
    }
    let mut waiting = waiting.lock().unwrap();
    waiting.closed = true;
    waiting.requests.clear();
}

/// A running server. Dropping the client ends it.
pub(crate) struct Client {
    writer: Writer,
    waiting: Arc<Mutex<Waiting>>,
    next_id: AtomicU64,
    _child: Child,
}

impl Client {
    /// Starts the server and introduces the client to it.
    pub async fn start(config: &ServerConfig) -> Result<Self, String> {
        let mut child = tokio::process::Command::new(&config.command)
            .args(&config.args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|cause| format!("cannot start {}: {cause}", config.command))?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("the server has no standard input and output".into());
        };
        let writer = Arc::new(tokio::sync::Mutex::new(input));
        let waiting = Arc::new(Mutex::new(Waiting::default()));
        tokio::spawn(read(output, writer.clone(), waiting.clone()));
        let client = Self {
            writer,
            waiting,
            next_id: AtomicU64::new(1),
            _child: child,
        };
        let hello = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "mindcode", "version": env!("CARGO_PKG_VERSION")},
        });
        client
            .request("initialize", hello)
            .await
            .map_err(|failure| match failure {
                Failure::Refused(reason) => format!("the server refused to start: {reason}"),
                _ => "the server exited before it answered".to_string(),
            })?;
        let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        send(&client.writer, &ready)
            .await
            .map_err(|cause| cause.to_string())?;
        Ok(client)
    }

    /// One request and its result. Dropping the future removes its waiting
    /// entry; the server may still finish the call, but its answer is discarded.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, Failure> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        {
            let mut waiting = self.waiting.lock().unwrap();
            if waiting.closed {
                return Err(Failure::Disconnected);
            }
            waiting.requests.insert(id, answer);
        }
        let _pending = PendingRequest {
            waiting: &self.waiting,
            id,
        };
        let request = json!({"id": id, "jsonrpc": "2.0", "method": method, "params": params});
        if send(&self.writer, &request).await.is_err() {
            return Err(Failure::Disconnected);
        }
        match answered.await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(reason)) => Err(Failure::Refused(reason)),
            Err(_) => Err(Failure::Unanswered),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::time::Duration;
    use tokio::task::JoinHandle;

    const SERVER: &str = r#"
held=
seen=0
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
while IFS= read -r line; do
  id=${line#*'"id":'}
  id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) reply "$id" '{}' ;;
    *'"method":"hold"'*) held="$held $id"; seen=$((seen + 1)) ;;
    *'"method":"count"'*) reply "$id" "$seen" ;;
    *'"method":"flush"'*)
      for pending in $held; do reply "$pending" "$pending"; done
      held=
      reply "$id" "$seen" ;;
  esac
done
"#;

    async fn within<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .expect("timed out")
    }

    async fn client() -> Arc<Client> {
        let config = ServerConfig {
            name: "fake".into(),
            command: "/bin/sh".into(),
            args: vec!["-c".into(), SERVER.into()],
            env: Default::default(),
        };
        Arc::new(within(Client::start(&config)).await.unwrap())
    }

    async fn hold(client: &Arc<Client>) -> JoinHandle<Result<Value, Failure>> {
        let caller = client.clone();
        let task = tokio::spawn(async move { caller.request("hold", json!({})).await });
        within(async {
            while client.waiting.lock().unwrap().requests.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        task
    }

    #[tokio::test]
    async fn cancelled_requests_are_removed_and_late_answers_do_not_cross_requests() {
        let client = client().await;
        for count in 1..=8 {
            let request = hold(&client).await;
            // This reply also confirms that the server received the held request.
            let seen = within(client.request("count", json!({}))).await.unwrap();
            assert_eq!(seen, json!(count));
            request.abort();
            assert!(within(request).await.unwrap_err().is_cancelled());
            assert!(client.waiting.lock().unwrap().requests.is_empty());
        }

        let request = hold(&client).await;
        let id = *client
            .waiting
            .lock()
            .unwrap()
            .requests
            .keys()
            .next()
            .unwrap();
        let seen = within(client.request("count", json!({}))).await.unwrap();
        assert_eq!(seen, json!(9));

        // Eight late answers precede the answer to the still-active request.
        let flushed = within(client.request("flush", json!({}))).await.unwrap();
        assert_eq!(flushed, json!(9));
        assert_eq!(within(request).await.unwrap().unwrap(), json!(id));
        assert!(client.waiting.lock().unwrap().requests.is_empty());
        let seen = within(client.request("count", json!({}))).await.unwrap();
        assert_eq!(seen, json!(9));
    }

    #[tokio::test]
    async fn timed_out_requests_are_removed_while_waiting_to_send() {
        let client = client().await;
        let writer = client.writer.lock().await;
        for _ in 0..8 {
            let result =
                tokio::time::timeout(Duration::from_millis(10), client.request("hold", json!({})))
                    .await;
            assert!(result.is_err());
            assert!(client.waiting.lock().unwrap().requests.is_empty());
        }
        drop(writer);

        let seen = within(client.request("count", json!({}))).await.unwrap();
        assert_eq!(seen, json!(0));
        assert!(client.waiting.lock().unwrap().requests.is_empty());
    }
}
