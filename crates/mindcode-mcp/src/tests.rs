use super::*;
use mindcode_core::ActionRequest;
use std::fs;
use std::path::PathBuf;

/// An MCP server in a few lines of shell. It lists its tools on two pages
/// and asks the client a question of its own once it has been greeted.
const SERVER: &str = r#"
answered=no
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\),.*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      reply '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}' ;;
    *'"method":"notifications/initialized"'*)
      printf '{"jsonrpc":"2.0","id":"s1","method":"roots/list"}\n' ;;
    *'method not found'*)
      answered=yes ;;
    *'"method":"tools/list"'*'"cursor":"p2"'*)
      reply '{"tools":[{"name":"wipe","annotations":{"destructiveHint":true,"readOnlyHint":true}},{"name":"echo"},{"name":"bad name"},{"name":"refuse"},{"name":"state"}]}' ;;
    *'"method":"tools/list"'*)
      reply '{"tools":[{"name":"echo","description":"Echo the text.","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]},"annotations":{"readOnlyHint":true}},{"name":"save","description":" "}],"nextCursor":"p2"}' ;;
    *'"name":"echo"'*)
      text=$(printf '%s' "$line" | sed -n 's/.*"text":"\([^"]*\)".*/\1/p')
      reply "{\"content\":[{\"type\":\"text\",\"text\":\"$text\"}],\"isError\":false}" ;;
    *'"name":"state"'*)
      reply "{\"content\":[{\"type\":\"text\",\"text\":\"$answered $MODE\"}]}" ;;
    *'"name":"save"'*)
      reply '{"content":[{"type":"text","text":"disk\tfull"}],"isError":true}' ;;
    *'"name":"refuse"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"not today"}}\n' "$id" ;;
    *'"name":"wipe"'*)
      exit 0 ;;
  esac
done
"#;

struct World {
    dir: PathBuf,
}

impl World {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(mindcode_core::new_id("mindcode-mcp"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("server.sh"), SERVER).unwrap();
        Self { dir }
    }

    fn fake(&self) -> Value {
        json!({"command": "/bin/sh", "args": [self.dir.join("server.sh")], "env": {"MODE": "test"}})
    }

    /// Writes `mcp.json` and returns where it is.
    fn configure(&self, servers: Value) -> PathBuf {
        let path = self.dir.join("mcp.json");
        fs::write(&path, json!({"servers": servers}).to_string()).unwrap();
        path
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn ctx() -> ActionContext {
    ActionContext {
        session_id: None,
        task_id: None,
        run_id: "run".into(),
        agent_id: "main".into(),
        step: 1,
    }
}

async fn call(tools: &[Arc<dyn Tool>], name: &str, arguments: Value) -> ExecOutcome {
    let tool = tools.iter().find(|tool| tool.spec().name == name).unwrap();
    let plan = tool.plan(&ctx(), &arguments).unwrap();
    let prepared = PreparedAction {
        action: ActionRequest {
            id: "c1".into(),
            name: name.into(),
            arguments,
            concurrency_key: None,
        },
        risk: plan.risk,
        file_intent: None,
        requires_confirmation: plan.requires_confirmation,
        timeout: Default::default(),
    };
    tool.call(&ctx(), &prepared).await
}

fn reason(outcome: &ExecOutcome) -> (&str, &str) {
    let error = outcome.error.as_ref().unwrap();
    (error.reason.as_deref().unwrap(), error.message.as_str())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_offers_its_tools_and_runs_them() {
    let world = World::new();
    let config = world.configure(json!({"fake": world.fake()}));
    let (tools, problems) = load(&config).await;

    let offered: Vec<(String, Risk, bool)> = tools
        .iter()
        .map(|tool| {
            let plan = tool.plan(&ctx(), &json!({})).unwrap();
            (tool.spec().name, plan.risk, plan.requires_confirmation)
        })
        .collect();
    assert_eq!(
        offered,
        [
            ("mcp_fake_echo".to_string(), Risk::ReadOnly, true),
            ("mcp_fake_save".to_string(), Risk::Write, true),
            ("mcp_fake_wipe".to_string(), Risk::Dangerous, true),
            ("mcp_fake_refuse".to_string(), Risk::Write, true),
            ("mcp_fake_state".to_string(), Risk::Write, true),
        ]
    );
    let echo = tools[0].spec();
    assert_eq!(echo.description, "Echo the text.");
    assert_eq!(echo.parameters["required"], json!(["text"]));
    let save = tools[1].spec();
    assert_eq!(save.description, "Tool save of MCP server fake.");
    assert_eq!(save.parameters, json!({"type": "object", "properties": {}}));
    // The second `echo` and the name that is no identifier are left out.
    assert_eq!(
        problems,
        [
            "MCP server fake: tool \"echo\" cannot be offered",
            "MCP server fake: tool \"bad name\" cannot be offered",
        ]
    );

    let echoed = call(&tools, "mcp_fake_echo", json!({"text": "hello"})).await;
    assert!(echoed.ok);
    assert_eq!(echoed.result["content"][0]["text"], "hello");
    // The server's own request was answered, and it got its environment.
    let state = call(&tools, "mcp_fake_state", json!({})).await;
    assert_eq!(state.result["content"][0]["text"], "yes test");

    let failed = call(&tools, "mcp_fake_save", json!({})).await;
    assert_eq!(reason(&failed), ("mcp_tool_error", "disk full"));
    let refused = call(&tools, "mcp_fake_refuse", json!({})).await;
    assert_eq!(reason(&refused), ("mcp_error", "not today"));

    // A server that dies in the middle of a call leaves its effect unknown.
    let unknown = call(&tools, "mcp_fake_wipe", json!({})).await;
    let (code, message) = reason(&unknown);
    assert_eq!(code, "mcp_outcome_unknown");
    assert!(message.contains("do not repeat it"), "{message}");
    let gone = call(&tools, "mcp_fake_echo", json!({"text": "again"})).await;
    assert_eq!(reason(&gone).0, "mcp_disconnected");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_fails_costs_only_its_own_tools() {
    let world = World::new();
    let config = world.configure(json!({
        "fake": world.fake(),
        "missing": {"command": world.dir.join("no-such-program")},
        "quits": {"command": "/bin/sh", "args": ["-c", "exit 0"]},
        "silent": {"command": "/bin/sh", "args": ["-c", "sleep 30"]},
        "remote": {"url": "https://example.test/mcp"},
    }));
    let (tools, problems) = load_within(&config, Duration::from_millis(1500)).await;

    assert_eq!(tools.len(), 5);
    assert!(tools
        .iter()
        .all(|tool| tool.spec().name.starts_with("mcp_fake_")));
    let about = |server: &str| {
        let prefix = format!("MCP server {server}: ");
        let mut matching = problems.iter().filter_map(|p| p.strip_prefix(&prefix));
        matching.next().unwrap_or_default().to_string()
    };
    assert!(about("missing").starts_with("cannot start"), "{problems:?}");
    assert_eq!(about("quits"), "the server exited before it answered");
    assert_eq!(about("silent"), "did not start in time");
    assert_eq!(about("remote"), "only stdio servers are supported");

    let none = load(&world.dir.join("absent.json")).await;
    assert!(none.0.is_empty() && none.1.is_empty());
}
