use super::risk;
use super::session::{CommandRequest, ExecError, ExecManager, ProcessSource, Reply, Wait};
use crate::{failure, Plan, Tool, Workspace};
use async_trait::async_trait;
use mindcode_core::{ActionContext, ActionTimeout, ExecOutcome, PreparedAction, Risk, ToolSpec};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The only variables a command inherits from this process.
const INHERITED_ENV: [&str; 5] = ["HOME", "LANG", "LC_ALL", "PATH", "TMPDIR"];
const SESSION_ENV: [&str; 5] = [
    "MINDCODE_SESSION_ID",
    "MINDCODE_AGENT_ID",
    "MINDCODE_WORKSPACE",
    "MINDCODE_CONFIG_DIR",
    "MINDCODE_DATA_DIR",
];
/// Added to a tool's own wait so that the runtime deadline never fires first.
const MARGIN: Duration = Duration::from_secs(5);

/// Processes are visible only to the agent and conversation that started them.
fn owner(ctx: &ActionContext) -> String {
    let scope = ctx.session_id.as_deref().unwrap_or(&ctx.run_id);
    format!("{}\u{1f}{scope}", ctx.agent_id)
}

fn outcome(reply: Result<Reply, ExecError>) -> ExecOutcome {
    match reply {
        Ok(reply) => ExecOutcome {
            ok: true,
            result: reply.result,
            error: None,
            silent_wait: reply.silent,
            // Only a command that ran to a clean exit can back a completion claim.
            evidence_valid: reply.exit_code == Some(0),
        },
        Err(error) => failure(error.code, error.message),
    }
}

fn millis(arguments: &Value, key: &str) -> Result<Option<Duration>, String> {
    match &arguments[key] {
        Value::Null => Ok(None),
        value => value
            .as_u64()
            .map(|ms| Some(Duration::from_millis(ms)))
            .ok_or_else(|| format!("{key} must not be negative")),
    }
}

fn session_id(arguments: &Value) -> Result<&str, String> {
    match arguments["session_id"].as_str() {
        Some(id) if !id.is_empty() => Ok(id),
        _ => Err("session_id must not be empty".into()),
    }
}

fn cursor(arguments: &Value) -> Result<Option<u64>, String> {
    match &arguments["cursor"] {
        Value::Null => Ok(None),
        value => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| "cursor must not be negative".into()),
    }
}

struct CommandCall {
    command: String,
    cwd: PathBuf,
    overrides: Vec<(String, String)>,
    tty: bool,
    wait: Wait,
    process_timeout: Option<Duration>,
}

struct CommandTool {
    workspace: Workspace,
    manager: Arc<ExecManager>,
}

impl CommandTool {
    fn parse(&self, arguments: &Value) -> Result<CommandCall, String> {
        let command = arguments["command"].as_str().unwrap_or_default();
        if command.trim().is_empty() {
            return Err("command must not be empty".into());
        }
        let cwd = self
            .workspace
            .resolve(arguments["cwd"].as_str().unwrap_or("."))?;
        if !cwd.is_dir() {
            return Err("cwd must be an existing directory".into());
        }
        let mut overrides = Vec::new();
        for (name, value) in arguments["env"].as_object().into_iter().flatten() {
            let valid_name = !name.is_empty() && !name.contains(['=', '\0']);
            match value.as_str() {
                Some(value) if valid_name && !value.contains('\0') => {
                    overrides.push((name.clone(), value.to_string()))
                }
                _ => return Err("env must map variable names to strings".into()),
            }
        }
        let tty = arguments["tty"].as_bool().unwrap_or(false);
        let yield_time = millis(arguments, "yield_time_ms")?;
        let completion = arguments["mode"].as_str() == Some("completion");
        Ok(CommandCall {
            command: command.to_string(),
            cwd,
            overrides,
            tty,
            wait: if completion {
                Wait::Completion
            } else {
                Wait::Output(yield_time)
            },
            process_timeout: millis(arguments, "process_timeout_ms")?,
        })
    }
}

#[async_trait]
impl Tool for CommandTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "command".into(),
            description:
                "Execute a shell command in any existing directory. By default wait briefly, then \
                return a session ID if the process is still running. The host streams output to \
                the command card and delivers the final result as a process_update, which can wake \
                the originating completed task once within its remaining budget. Continue independent \
                work, or end the turn and wait for that event. \
                Do not repeatedly query output to wait for completion. Use mode=completion only \
                when the call must wait until exit; process_timeout_ms sets a process deadline. \
                Run and task budgets still apply. Do not rerun a command \
                that has already started or claim it finished while state=running. Use \
                write_stdin to send input or read output without writing, close_stdin for EOF, \
                and kill_session to stop it. \
                For Git inspection use git --no-pager to avoid an interactive pager."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "cwd": {
                        "type": "string",
                        "description": "Working directory; defaults to the workspace root. \
                            Relative paths resolve from the workspace. Absolute paths and \
                            paths outside the workspace are allowed.",
                    },
                    "env": {"type": "object", "additionalProperties": {"type": "string"}},
                    "tty": {
                        "type": "boolean",
                        "description": "Allocate a PTY for interactive programs that need a terminal.",
                    },
                    "yield_time_ms": {
                        "type": "integer",
                        "description": "In session mode, maximum time before returning a session; \
                            capped by the runtime. Defaults to 10 seconds; ignored in completion mode.",
                    },
                    "process_timeout_ms": {
                        "type": "integer",
                        "description": "Terminate the process after this long.",
                    },
                    "mode": {"type": "string", "enum": ["completion", "session"]},
                },
                "required": ["command"],
                "additionalProperties": false,
            }),
        }
    }

    fn plan(&self, _: &ActionContext, arguments: &Value) -> Result<Plan, String> {
        let call = self.parse(arguments)?;
        let config = self.manager.config();
        let timeout = match call.wait {
            Wait::Completion => ActionTimeout::Unlimited,
            Wait::Output(_) => ActionTimeout::After(config.max_session_wait + MARGIN),
        };
        Ok(Plan {
            requires_confirmation: true,
            timeout,
            ..Plan::new(risk::assess(&call.command, !call.overrides.is_empty()))
        })
    }

    async fn call(&self, ctx: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let call = match self.parse(&prepared.action.arguments) {
            Ok(call) => call,
            Err(message) => return failure("invalid_argument", message),
        };
        let mut env: Vec<(String, String)> = INHERITED_ENV
            .iter()
            .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
            .collect();
        if call.tty {
            env.push(("TERM".into(), "xterm".into()));
        }
        env.extend(
            call.overrides
                .into_iter()
                .filter(|(name, _)| !SESSION_ENV.contains(&name.as_str())),
        );
        env.push(("MINDCODE_AGENT_ID".into(), ctx.agent_id.clone()));
        env.push((
            "MINDCODE_WORKSPACE".into(),
            self.workspace.root().display().to_string(),
        ));
        if let Some(session) = self.manager.session_environment.as_ref().filter(|session| {
            ctx.agent_id == "main" && ctx.session_id.as_deref() == Some(&session.session_id)
        }) {
            env.extend([
                ("MINDCODE_SESSION_ID".into(), session.session_id.clone()),
                (
                    "MINDCODE_CONFIG_DIR".into(),
                    session.config_dir.display().to_string(),
                ),
                (
                    "MINDCODE_DATA_DIR".into(),
                    session.data_dir.display().to_string(),
                ),
            ]);
        }
        let command = risk::hardened(&call.command, prepared.risk);
        let request = CommandRequest {
            command: &command,
            cwd: &call.cwd,
            env,
            tty: call.tty,
            wait: call.wait,
            process_timeout: call.process_timeout,
            source: Some(ProcessSource {
                context: ctx.clone(),
                action: prepared.action.clone(),
            }),
        };
        outcome(self.manager.command(&owner(ctx), request).await)
    }
}

struct WriteStdinTool {
    manager: Arc<ExecManager>,
}

#[async_trait]
impl Tool for WriteStdinTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_stdin".into(),
            description: "Read or wait for output from an owned process session, optionally \
                sending input. Omit data or pass an empty string to read without writing any \
                bytes, including after stdin is closed or the process exits. Non-empty data \
                is sent exactly as provided: use it only for actual input, never send a newline \
                just to query output, and never resend input already submitted. Terminal echo \
                alone does not mean a command completed; check state and exit_code. Use \
                yield_time_ms to wait rather than making rapid repeated calls. The host also \
                monitors later output and completion."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "session_id": {"type": "string"},
                    "data": {
                        "type": "string",
                        "description": "Input to send exactly as provided. Omit or use an empty \
                            string to read output without sending input. A newline is real input.",
                    },
                    "cursor": {
                        "type": "integer",
                        "description": "Output byte offset to read from; omit for incremental \
                            output or use a previous cursor_end.",
                    },
                    "yield_time_ms": {
                        "type": "integer",
                        "description": "Maximum time to wait for output; capped by the runtime.",
                    },
                },
                "required": ["session_id"],
                "additionalProperties": false,
            }),
        }
    }

    fn plan(&self, _: &ActionContext, arguments: &Value) -> Result<Plan, String> {
        let id = session_id(arguments)?;
        let risk = if arguments["data"].as_str().unwrap_or_default().is_empty() {
            Risk::ReadOnly
        } else {
            Risk::Write
        };
        cursor(arguments)?;
        millis(arguments, "yield_time_ms")?;
        Ok(Plan {
            timeout: ActionTimeout::After(self.manager.config().max_session_wait + MARGIN),
            concurrency_key: Some(format!("exec:{id}")),
            ..Plan::new(risk)
        })
    }

    async fn call(&self, ctx: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let arguments = &prepared.action.arguments;
        let parsed = session_id(arguments)
            .and_then(|id| Ok((id, cursor(arguments)?, millis(arguments, "yield_time_ms")?)));
        match parsed {
            Ok((id, cursor, limit)) => {
                let data = arguments["data"].as_str().unwrap_or_default();
                let owner = owner(ctx);
                let reply = self.manager.write_stdin(&owner, id, data, cursor, limit);
                outcome(reply.await)
            }
            Err(message) => failure("invalid_argument", message),
        }
    }
}

struct CloseStdinTool {
    manager: Arc<ExecManager>,
}

#[async_trait]
impl Tool for CloseStdinTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "close_stdin".into(),
            description: "Close an owned process session's stdin to deliver EOF.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"session_id": {"type": "string"}},
                "required": ["session_id"],
                "additionalProperties": false,
            }),
        }
    }

    fn plan(&self, _: &ActionContext, arguments: &Value) -> Result<Plan, String> {
        session_id(arguments)?;
        Ok(Plan::new(Risk::Write))
    }

    async fn call(&self, ctx: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        match session_id(&prepared.action.arguments) {
            Ok(id) => outcome(self.manager.close_stdin(&owner(ctx), id)),
            Err(message) => failure("invalid_argument", message),
        }
    }
}

struct KillSessionTool {
    manager: Arc<ExecManager>,
}

#[async_trait]
impl Tool for KillSessionTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kill_session".into(),
            description: "Terminate an owned process session and its whole process group.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "session_id": {"type": "string"},
                    "signal": {"type": "string"},
                    "grace_ms": {"type": "integer"},
                },
                "required": ["session_id"],
                "additionalProperties": false,
            }),
        }
    }

    fn plan(&self, _: &ActionContext, arguments: &Value) -> Result<Plan, String> {
        session_id(arguments)?;
        millis(arguments, "grace_ms")?;
        Ok(Plan {
            timeout: ActionTimeout::After(self.manager.config().max_session_wait + MARGIN + MARGIN),
            ..Plan::new(Risk::Dangerous)
        })
    }

    async fn call(&self, ctx: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let arguments = &prepared.action.arguments;
        let parsed = session_id(arguments).and_then(|id| Ok((id, millis(arguments, "grace_ms")?)));
        match parsed {
            Ok((id, grace)) => {
                let signal = arguments["signal"].as_str();
                outcome(self.manager.kill(&owner(ctx), id, signal, grace).await)
            }
            Err(message) => failure("invalid_argument", message),
        }
    }
}

/// `command`, `write_stdin`, `close_stdin` and `kill_session`,
/// all operating on the sessions of one manager.
pub fn exec_tools(workspace: &Workspace, manager: Arc<ExecManager>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(CommandTool {
            workspace: workspace.clone(),
            manager: manager.clone(),
        }),
        Arc::new(WriteStdinTool {
            manager: manager.clone(),
        }),
        Arc::new(CloseStdinTool {
            manager: manager.clone(),
        }),
        Arc::new(KillSessionTool { manager }),
    ]
}

#[cfg(test)]
mod tests {
    use super::super::{ExecConfig, SessionEnvironment};
    use super::*;
    use crate::testing::TempDir;
    use crate::{builtin_tools, ToolExecutor, ToolRegistry};
    use mindcode_core::{ActionExecutor, ActionRequest, ExecutionPermit};

    struct Fixture {
        _dir: TempDir,
        executor: ToolExecutor,
        ctx: ActionContext,
        specs: Vec<ToolSpec>,
        updates: tokio::sync::mpsc::Receiver<super::super::ProcessUpdate>,
    }

    fn fixture() -> Fixture {
        let dir = TempDir::new();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let (updates, receiver) = tokio::sync::mpsc::channel(64);
        let manager = Arc::new(
            ExecManager::new(ExecConfig::default())
                .with_updates(updates)
                .with_session_environment(SessionEnvironment {
                    session_id: "s1".into(),
                    config_dir: dir.path().join("custom config"),
                    data_dir: dir.path().join("custom data"),
                }),
        );
        let mut registry = ToolRegistry::new();
        for tool in builtin_tools(&workspace, manager) {
            registry.register(tool).unwrap();
        }
        let specs = registry.specs();
        Fixture {
            _dir: dir,
            executor: ToolExecutor::new(Arc::new(registry)),
            ctx: ActionContext {
                session_id: Some("s1".into()),
                run_id: "r1".into(),
                agent_id: "main".into(),
                ..ActionContext::default()
            },
            specs,
            updates: receiver,
        }
    }

    impl Fixture {
        fn prepare(&self, name: &str, arguments: Value) -> Result<PreparedAction, String> {
            let action = ActionRequest {
                id: "a1".into(),
                name: name.into(),
                arguments,
                concurrency_key: None,
            };
            self.executor
                .prepare(&self.ctx, &action)
                .map_err(|error| error.message)
        }

        async fn run(&self, name: &str, arguments: Value) -> ExecOutcome {
            let prepared = self.prepare(name, arguments).unwrap();
            let permit = ExecutionPermit::issue("r1", "a1");
            self.executor.execute(&self.ctx, &prepared, permit).await
        }
    }

    #[test]
    fn builtin_tools_are_offered_in_a_fixed_order() {
        let names: Vec<String> = fixture().specs.into_iter().map(|spec| spec.name).collect();
        assert_eq!(
            names,
            [
                "read",
                "write",
                "edit",
                "command",
                "write_stdin",
                "close_stdin",
                "kill_session"
            ]
        );
    }

    #[test]
    fn command_plans_reflect_risk_and_waiting_mode() {
        let fixture = fixture();
        let ls = fixture
            .prepare("command", json!({"command": "ls"}))
            .unwrap();
        assert_eq!(ls.risk, Risk::ReadOnly);
        assert!(ls.requires_confirmation);
        assert_eq!(ls.timeout, ActionTimeout::After(Duration::from_secs(35)));

        let build = fixture
            .prepare("command", json!({"command": "make", "mode": "session"}))
            .unwrap();
        assert_eq!(build.risk, Risk::Write);
        assert_eq!(build.timeout, ActionTimeout::After(Duration::from_secs(35)));

        let env = fixture
            .prepare("command", json!({"command": "ls", "env": {"A": "1"}}))
            .unwrap();
        assert_eq!(env.risk, Risk::Write);
        let rm = fixture
            .prepare("command", json!({"command": "rm -rf sub"}))
            .unwrap();
        assert_eq!(rm.risk, Risk::Dangerous);

        for bad in [
            json!({"command": "  "}),
            json!({"command": "ls", "cwd": "missing"}),
            json!({"command": "ls", "env": {"A=B": "1"}}),
            json!({"command": "ls", "env": {"A": 1}}),
            json!({"command": "ls", "yield_time_ms": -1}),
            json!({"command": "ls", "mode": "other"}),
        ] {
            assert!(fixture.prepare("command", bad.clone()).is_err(), "{bad}");
        }

        let input = fixture
            .prepare("write_stdin", json!({"session_id": "x", "data": "help\n"}))
            .unwrap();
        assert_eq!(input.risk, Risk::Write);
        for arguments in [
            json!({"session_id": "x"}),
            json!({"session_id": "x", "data": ""}),
        ] {
            let read = fixture.prepare("write_stdin", arguments).unwrap();
            assert_eq!(read.risk, Risk::ReadOnly);
            assert_eq!(read.action.concurrency_key.as_deref(), Some("exec:x"));
        }
        let newline = fixture
            .prepare("write_stdin", json!({"session_id": "x", "data": "\n"}))
            .unwrap();
        assert_eq!(newline.risk, Risk::Write);
        let finite = fixture
            .prepare(
                "command",
                json!({"command": "make", "mode":"completion", "yield_time_ms": 1}),
            )
            .unwrap();
        assert_eq!(finite.timeout, ActionTimeout::Unlimited);
        let kill = fixture
            .prepare("kill_session", json!({"session_id": "x"}))
            .unwrap();
        assert_eq!(kill.risk, Risk::Dangerous);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn command_runs_in_the_requested_directory() {
        let fixture = fixture();
        let done = fixture
            .run("command", json!({"command": "pwd", "cwd": "sub"}))
            .await;
        assert!(done.ok && done.evidence_valid && !done.silent_wait);
        assert!(done.result["output"].as_str().unwrap().ends_with("/sub\n"));

        let outside = TempDir::new();
        std::os::unix::fs::symlink(outside.path(), fixture._dir.path().join("outside-link"))
            .unwrap();
        let relative = PathBuf::from("..").join(outside.path().file_name().unwrap());
        for cwd in [
            outside.path().to_path_buf(),
            relative,
            PathBuf::from("outside-link"),
        ] {
            let done = fixture
                .run("command", json!({"command": "pwd", "cwd": cwd}))
                .await;
            assert!(done.ok && done.evidence_valid, "{done:?}");
            assert_eq!(
                done.result["output"],
                format!("{}\n", outside.path().display())
            );
        }

        let failed = fixture.run("command", json!({"command": "exit 2"})).await;
        assert!(failed.ok && !failed.evidence_valid);
        assert_eq!(failed.result["exit_code"], 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn command_session_environment_is_bound_to_the_caller() {
        let fixture = fixture();
        let outside = TempDir::new();
        for tty in [false, true] {
            let done = fixture
                .run(
                    "command",
                    json!({
                        "command": "printenv",
                        "cwd": outside.path(),
                        "mode": "completion",
                        "tty": tty,
                        "env": {
                            "MINDCODE_SESSION_ID": "other-session",
                            "MINDCODE_AGENT_ID": "other-agent",
                            "MINDCODE_WORKSPACE": "/wrong-workspace",
                            "MINDCODE_CONFIG_DIR": "/wrong-config",
                            "MINDCODE_DATA_DIR": "/wrong-data",
                            "EXTRA": "kept"
                        }
                    }),
                )
                .await;
            assert!(done.ok && done.evidence_valid, "{done:?}");
            let output = done.result["output"].as_str().unwrap();
            let env: std::collections::HashMap<_, _> = output
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect();
            assert_eq!(env["MINDCODE_SESSION_ID"], "s1");
            assert_eq!(env["MINDCODE_AGENT_ID"], "main");
            assert_eq!(
                env["MINDCODE_WORKSPACE"],
                fixture._dir.path().to_str().unwrap()
            );
            assert_eq!(
                env["MINDCODE_CONFIG_DIR"],
                fixture._dir.path().join("custom config").to_str().unwrap()
            );
            assert_eq!(
                env["MINDCODE_DATA_DIR"],
                fixture._dir.path().join("custom data").to_str().unwrap()
            );
            assert_eq!(env["EXTRA"], "kept");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn commands_without_a_matching_main_session_have_no_registration_address() {
        let mut fixture = fixture();
        for (agent, session) in [
            ("a1", Some("s1-a1")),
            ("main", None),
            ("main", Some("other")),
        ] {
            fixture.ctx.agent_id = agent.into();
            fixture.ctx.session_id = session.map(str::to_owned);
            let done = fixture
                .run(
                    "command",
                    json!({"command": "printenv", "mode": "completion", "env": {
                        "MINDCODE_SESSION_ID": "s1",
                        "MINDCODE_AGENT_ID": "main",
                        "MINDCODE_CONFIG_DIR": "/wrong-config",
                        "MINDCODE_DATA_DIR": "/wrong-data"
                    }}),
                )
                .await;
            assert!(done.ok && done.evidence_valid, "{done:?}");
            let output = done.result["output"].as_str().unwrap();
            assert!(output
                .lines()
                .any(|line| line == format!("MINDCODE_AGENT_ID={agent}")));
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
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_is_driven_through_the_tools() {
        let mut fixture = fixture();
        let started = fixture
            .run(
                "command",
                json!({"command": "cat", "mode": "session", "yield_time_ms": 50}),
            )
            .await;
        assert_eq!(started.result["state"], "running");
        let id = started.result["session_id"].as_str().unwrap();

        for arguments in [
            json!({"session_id": id, "yield_time_ms": 0}),
            json!({"session_id": id, "data": "", "yield_time_ms": 0}),
        ] {
            let idle = fixture.run("write_stdin", arguments).await;
            assert!(idle.ok && idle.silent_wait);
            assert_eq!(idle.result["state"], "running");
            assert_eq!(idle.result["output"], "");
        }

        let wrote = fixture
            .run(
                "write_stdin",
                json!({"session_id": id, "data": "ping\n", "yield_time_ms": 5000}),
            )
            .await;
        assert_eq!(wrote.result["output"], "ping\n");

        assert!(
            fixture
                .run("close_stdin", json!({"session_id": id}))
                .await
                .ok
        );
        let after_eof = fixture
            .run(
                "write_stdin",
                json!({
                    "session_id": id, "cursor": 0, "yield_time_ms": 0,
                }),
            )
            .await;
        assert!(after_eof.ok);
        assert_eq!(after_eof.result["output"], "ping\n");
        let done = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let update = fixture.updates.recv().await.unwrap();
                if update.finished {
                    break update;
                }
            }
        })
        .await
        .unwrap();
        assert!(done.detached);
        assert_eq!(done.source.action.id, "a1");
        assert_eq!(done.result["output"], "ping\n");
        assert_eq!(done.result["exit_code"], 0);
        let ended = fixture
            .run(
                "write_stdin",
                json!({"session_id": id, "data": "", "cursor": 0}),
            )
            .await;
        assert!(ended.ok && ended.evidence_valid);
        assert_eq!(ended.result["state"], "exited");
        assert_eq!(ended.result["output"], "ping\n");
        let unknown = fixture
            .run("close_stdin", json!({"session_id": "nope"}))
            .await;
        assert_eq!(
            unknown.error.unwrap().reason.as_deref(),
            Some("session_not_found")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn finite_commands_stream_output_without_returning_early() {
        let mut fixture = fixture();
        let (_, mut updates) = tokio::sync::mpsc::channel(1);
        std::mem::swap(&mut updates, &mut fixture.updates);
        let command = fixture.run("command", json!({
            "command": "printf 'first\\n'; while [ ! -f release ]; do sleep 0.02; done; printf 'last\\n'",
            "yield_time_ms": 1, "mode":"completion",
        }));
        tokio::pin!(command);
        tokio::select! {
            result = &mut command => panic!("returned before release: {result:?}"),
            update = async {
                loop {
                    let update = updates.recv().await.unwrap();
                    if update.result["output"].as_str().unwrap().contains("first") {
                        break update;
                    }
                }
            } => {
                assert!(!update.finished && !update.detached);
                assert_eq!(update.source.action.id, "a1");
            },
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("no live output"),
        }
        std::fs::write(fixture._dir.path().join("release"), "").unwrap();
        let done = tokio::time::timeout(Duration::from_secs(5), command)
            .await
            .unwrap();
        assert!(done.evidence_valid);
        assert!(done.result["session_id"].is_null());
        assert_eq!(done.result["output"], "first\nlast\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn kill_session_ends_a_background_process() {
        let fixture = fixture();
        let started = fixture
            .run(
                "command",
                json!({"command": "sleep 30", "mode": "session", "yield_time_ms": 20}),
            )
            .await;
        let id = started.result["session_id"].as_str().unwrap();
        let killed = fixture.run("kill_session", json!({"session_id": id})).await;
        assert_eq!(killed.result["state"], "signaled");
        assert_eq!(killed.result["signal"], "SIGTERM");
        assert!(!killed.evidence_valid);
    }
}
