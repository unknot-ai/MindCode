mod maintenance;
mod sessions;
mod turn;

use mindcode_acp::{ext, Owners};
use mindcode_config::{Config, Paths, Profile};
use serde_json::json;
use std::path::PathBuf;
use std::process::ExitCode;
use tokio::task::LocalSet;

const HELP: &str = "\
用法:
  mindcode [选项]                  启动交互式 TUI
  mindcode [选项] <提示>            执行一次任务，结果写到标准输出
  mindcode chat -m <提示>          同上
  mindcode --tui <提示>            启动 TUI 并发送第一条消息
  mindcode task run <提示>         在后台执行任务，输出会话 ID
  mindcode task list               列出仍在运行的会话
  mindcode task cancel <会话ID>    取消会话当前的任务
  mindcode session list            列出全部会话及心跳状态
  mindcode session stop <会话ID>   停止会话服务，保留历史
  mindcode session delete <会话ID> 删除已停止会话的数据
  mindcode update                  更新到最新版（校验 SHA256）
  mindcode uninstall                       卸载程序，保留配置与历史记录
  mindcode config                  显示生效的配置
  mindcode acp                     ACP stdio 服务，供 TUI 与编辑器连接

选项:
  --workspace <目录>      工作区，默认当前目录
  --resume <会话ID>       继续已有会话
  --model <提供方/模型>   本次任务使用的模型（TUI 内用 /model 切换）
  --approval <模式>       ask_user、full_accept 或 read_only
  --demo                  固定样例的布局演示
  --version, -V           显示版本号
  -h, --help              显示本帮助

关闭 TUI 只断开连接，未结束的任务在后台继续；用 --resume 接管，用 task cancel 取消。
";

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Version,
    Demo,
    Tui { prompt: Option<String> },
    Once { prompt: String },
    TaskRun { prompt: String },
    TaskList,
    TaskCancel { session: String },
    SessionList,
    SessionStop { session: String },
    SessionDelete { session: String },
    Update,
    Uninstall,
    Config,
    Acp,
    Serve,
}

#[derive(Debug, PartialEq)]
struct Cli {
    command: Command,
    workspace: Option<PathBuf>,
    resume: Option<String>,
    model: Option<String>,
    approval: Option<String>,
    profile: Option<String>,
    session_id: Option<String>,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Cli, String> {
    let mut cli = Cli {
        command: Command::Help,
        workspace: None,
        resume: None,
        model: None,
        approval: None,
        profile: None,
        session_id: None,
    };
    let (mut tui, mut demo, mut message) = (false, false, None);
    let mut words = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} 需要一个参数"));
        match arg.as_str() {
            "--workspace" => cli.workspace = Some(PathBuf::from(value()?)),
            "--resume" => cli.resume = Some(value()?),
            "--model" => cli.model = Some(value()?),
            "--approval" => cli.approval = Some(value()?),
            "--profile" => cli.profile = Some(value()?),
            "--session-id" => cli.session_id = Some(value()?),
            "-m" | "--message" => message = Some(value()?),
            "--tui" => tui = true,
            "--demo" => demo = true,
            "-h" | "--help" => return Ok(cli),
            "-V" | "--version" => {
                cli.command = Command::Version;
                return Ok(cli);
            }
            "--" => {
                words.extend(args);
                break;
            }
            flag if flag.starts_with('-') && flag.len() > 1 => {
                return Err(format!("不支持的参数：{flag}"))
            }
            _ => words.push(arg),
        }
    }
    if tui && demo {
        return Err("--tui 与 --demo 只能选择一个".into());
    }
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    cli.command = match words.as_slice() {
        [] if demo => Command::Demo,
        [] => Command::Tui { prompt: None },
        ["serve"] => Command::Serve,
        ["acp"] => Command::Acp,
        ["update"] => Command::Update,
        ["update", ..] => return Err("用法：mindcode update".into()),
        ["uninstall"] => Command::Uninstall,
        ["uninstall", ..] => return Err("用法：mindcode uninstall".into()),
        ["config"] => Command::Config,
        ["session", "list"] => Command::SessionList,
        ["session", "stop", session] => Command::SessionStop {
            session: session.to_string(),
        },
        ["session", "delete", session] => Command::SessionDelete {
            session: session.to_string(),
        },
        ["session", ..] => {
            return Err(
                "用法：mindcode session list | session stop <会话ID> | session delete <会话ID>"
                    .into(),
            )
        }
        ["task", "list"] => Command::TaskList,
        ["task", "cancel", session] => Command::TaskCancel {
            session: session.to_string(),
        },
        ["task", "run", prompt @ ..] if !prompt.is_empty() => Command::TaskRun {
            prompt: prompt.join(" "),
        },
        ["task", ..] => {
            return Err("用法：mindcode task run <提示> | task list | task cancel <会话ID>".into())
        }
        ["chat"] => Command::Once {
            prompt: message.ok_or("chat 需要 -m <提示>")?,
        },
        prompt if tui => Command::Tui {
            prompt: Some(prompt.join(" ")),
        },
        prompt => Command::Once {
            prompt: prompt.join(" "),
        },
    };
    if (tui || demo) && matches!(cli.command, Command::Update | Command::Uninstall) {
        return Err("更新或卸载不能与 --tui、--demo 一起使用".into());
    }
    if matches!(
        cli.command,
        Command::SessionList | Command::SessionStop { .. } | Command::SessionDelete { .. }
    ) && (tui || demo || cli.resume.is_some() || cli.session_id.is_some())
    {
        return Err("session 命令不能与 --tui、--demo、--resume 或 --session-id 一起使用".into());
    }
    Ok(cli)
}

fn workspace(path: Option<PathBuf>) -> Result<PathBuf, String> {
    let path = match path {
        Some(path) => path,
        None => std::env::current_dir().map_err(|cause| cause.to_string())?,
    };
    match path.canonicalize() {
        Ok(path) if path.is_dir() => Ok(path),
        _ => Err(format!("工作区不存在：{}", path.display())),
    }
}

fn owners(paths: &Paths, profile: Profile) -> Result<Owners, String> {
    Ok(Owners {
        run_dir: paths.run(),
        program: std::env::current_exe().map_err(|cause| cause.to_string())?,
        profile,
    })
}

async fn status(owners: &Owners, session: &str) -> Option<ext::Status> {
    let stream = owners.connect(session).await?;
    let status = mindcode_acp::call(stream, &ext::wire(ext::STATUS), json!({}))
        .await
        .ok()?;
    serde_json::from_value(status).ok()
}

async fn list(owners: &Owners) {
    for session in owners.running().await {
        let Some(status) = status(owners, &session).await else {
            continue;
        };
        let task = match &status.task {
            Some(task) => task.status.as_str(),
            None => "IDLE",
        };
        println!("{session}\t{task}\t{}\t{}", status.model, status.workspace);
    }
}

/// Tells the user about tasks the TUI left running in this workspace.
async fn left_behind(owners: &Owners, workspace: &str) {
    for session in owners.running().await {
        let Some(status) = status(owners, &session).await else {
            continue;
        };
        let unfinished = status.task.is_some_and(|task| {
            matches!(
                task.status.as_str(),
                "RUNNING" | "WAITING_INPUT" | "PAUSED_DECISION"
            )
        });
        if unfinished && status.workspace == workspace {
            eprintln!(
                "会话 {session} 的任务仍在后台。接管：mindcode --resume {session}；取消：mindcode task cancel {session}"
            );
        }
    }
}

fn show(paths: &Paths) -> Result<(), String> {
    let config = Config::load(&paths.config_dir).map_err(|cause| cause.to_string())?;
    println!("配置目录  {}", paths.config_dir.display());
    println!("数据目录  {}", paths.data_dir.display());
    match config.resolve(None, None) {
        Ok(choice) => println!("默认模型  {}/{}", choice.provider, choice.model.id),
        Err(cause) => println!("默认模型  不可用（{cause}）"),
    }
    println!("审批模式  {}", config.approval.as_str());
    for (provider, model) in config.catalog() {
        println!("模型      {provider}/{}", model.id);
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<u8, String> {
    let boxed = |cause: Box<dyn std::error::Error>| cause.to_string();
    match cli.command {
        Command::Help => {
            print!("{HELP}");
            return Ok(0);
        }
        Command::Version => {
            println!("mindcode v{}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        Command::Update => return maintenance::update(),
        Command::Uninstall => return maintenance::uninstall(),
        Command::Demo => return mindcode_tui::demo().await.map(|()| 0).map_err(boxed),
        _ => {}
    }
    let paths = Paths::from_env().map_err(|cause| cause.to_string())?;
    let profile = match &cli.profile {
        Some(name) => Some(Profile::parse(name).map_err(|cause| cause.to_string())?),
        None => None,
    };
    let detach = matches!(cli.command, Command::TaskRun { .. });
    match cli.command {
        Command::Help | Command::Version | Command::Demo | Command::Update | Command::Uninstall => {
            Ok(0)
        }
        Command::Config => show(&paths).map(|()| 0),
        Command::SessionList => {
            sessions::list(&paths, &owners(&paths, Profile::Task)?).await?;
            Ok(0)
        }
        Command::SessionStop { session } => {
            sessions::stop(&paths, &owners(&paths, Profile::Task)?, &session).await?;
            println!("已停止会话 {session}，历史已保留");
            Ok(0)
        }
        Command::SessionDelete { session } => {
            mindcode_server::delete_session(&paths, &session)?;
            println!("已删除会话 {session}");
            Ok(0)
        }
        Command::TaskList => {
            list(&owners(&paths, Profile::Task)?).await;
            Ok(0)
        }
        Command::TaskCancel { session } => {
            let owners = owners(&paths, Profile::Task)?;
            let Some(stream) = owners.connect(&session).await else {
                return Err(format!("会话 {session} 没有在运行"));
            };
            mindcode_acp::notify(stream, "session/cancel", json!({"sessionId": session}))
                .await
                .map_err(|cause| cause.to_string())?;
            Ok(0)
        }
        Command::Serve => {
            let resume = cli.resume.is_some();
            let session = cli
                .resume
                .or(cli.session_id)
                .ok_or("serve 需要 --session-id 或 --resume")?;
            let mut options =
                mindcode_server::Options::new(paths, session, workspace(cli.workspace)?);
            options.resume = resume;
            options.profile = profile.unwrap_or(Profile::Interactive);
            LocalSet::new()
                .run_until(mindcode_server::serve(options))
                .await
                .map(|()| 0)
        }
        Command::Acp => {
            let owners = owners(&paths, profile.unwrap_or(Profile::Interactive))?;
            let history_dir = paths.conversations();
            let list = move |request| mindcode_server::list_sessions(history_dir.clone(), request);
            let connect = move |session: String, cwd: PathBuf, resume: bool| {
                let owners = owners.clone();
                async move { owners.open(&session, &cwd, resume).await }
            };
            mindcode_acp::bridge_with_auth(
                tokio::io::stdin(),
                tokio::io::stdout(),
                connect,
                list,
                paths.config_dir,
            )
            .await
            .map(|()| 0)
            .map_err(|cause| cause.to_string())
        }
        Command::Tui { prompt } => {
            let workspace = workspace(cli.workspace)?;
            let owners = owners(&paths, Profile::Interactive)?;
            let launch = mindcode_tui::Launch {
                program: owners.program.clone(),
                args: vec!["acp".into()],
                workspace: workspace.clone(),
                initial_prompt: prompt,
                resume_session: cli.resume,
            };
            let outcome = mindcode_tui::run(launch).await.map_err(boxed);
            left_behind(&owners, &workspace.display().to_string()).await;
            outcome.map(|()| 0)
        }
        Command::Once { prompt } | Command::TaskRun { prompt } => {
            let fallback = if detach {
                Profile::Task
            } else {
                Profile::OneShot
            };
            let turn = turn::Turn {
                owners: owners(&paths, profile.unwrap_or(fallback))?,
                workspace: workspace(cli.workspace)?,
                resume: cli.resume,
                model: cli.model,
                approval: cli.approval,
                prompt,
                detach,
            };
            LocalSet::new().run_until(turn::run(turn)).await
        }
    }
}

fn main() -> ExitCode {
    let cli = match parse(std::env::args().skip(1)) {
        Ok(cli) => cli,
        Err(message) => {
            eprintln!("{message}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(cause) => {
            eprintln!("{cause}");
            return ExitCode::FAILURE;
        }
    };
    let outcome = runtime.block_on(run(cli));
    // A thread may still be blocked reading standard input.
    runtime.shutdown_background();
    match outcome {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(line: &str) -> Result<Command, String> {
        parse(line.split_whitespace().map(str::to_string)).map(|cli| cli.command)
    }

    #[test]
    fn the_first_word_picks_the_command() {
        assert_eq!(command(""), Ok(Command::Tui { prompt: None }));
        assert_eq!(command("--demo"), Ok(Command::Demo));
        assert_eq!(command("--help --bogus"), Ok(Command::Help));
        assert_eq!(command("--version"), Ok(Command::Version));
        assert_eq!(command("-V"), Ok(Command::Version));
        assert_eq!(command("acp"), Ok(Command::Acp));
        assert_eq!(command("config"), Ok(Command::Config));
        assert_eq!(command("task list"), Ok(Command::TaskList));
        assert_eq!(
            command("task cancel s1"),
            Ok(Command::TaskCancel {
                session: "s1".into()
            })
        );
        assert_eq!(
            command("task run fix the bug"),
            Ok(Command::TaskRun {
                prompt: "fix the bug".into()
            })
        );
        assert_eq!(
            command("fix the bug"),
            Ok(Command::Once {
                prompt: "fix the bug".into()
            })
        );
        assert_eq!(
            command("chat -m hello"),
            Ok(Command::Once {
                prompt: "hello".into()
            })
        );
        assert_eq!(
            command("--tui hello"),
            Ok(Command::Tui {
                prompt: Some("hello".into())
            })
        );
        assert_eq!(
            command("-- --not-a-flag"),
            Ok(Command::Once {
                prompt: "--not-a-flag".into()
            })
        );
        for bad in [
            "--bogus",
            "task",
            "task run",
            "task cancel",
            "chat",
            "--tui --demo",
            "--model",
        ] {
            assert!(command(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn maintenance_commands_are_explicit() {
        assert_eq!(command("update"), Ok(Command::Update));
        assert_eq!(command("uninstall"), Ok(Command::Uninstall));
        for bad in [
            "update 0.2.1",
            "update v0.2.1",
            "update a b",
            "uninstall extra",
            "uninstall --yes",
            "uninstall --dry-run",
            "--yes hello",
            "--tui update",
            "--demo uninstall",
        ] {
            assert!(command(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn session_commands_require_an_explicit_action_and_id() {
        assert_eq!(command("session list"), Ok(Command::SessionList));
        assert_eq!(
            command("session stop s1"),
            Ok(Command::SessionStop {
                session: "s1".into()
            })
        );
        assert_eq!(
            command("session delete s1"),
            Ok(Command::SessionDelete {
                session: "s1".into()
            })
        );
        for bad in [
            "session",
            "session stop",
            "session delete",
            "session unknown",
            "session list s1",
            "session delete s1 s2",
            "--tui session stop s1",
            "session delete s1 --resume s2",
        ] {
            assert!(command(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn options_are_kept_wherever_they_appear() {
        let line = "--model p/m hello --workspace /w --approval read_only --resume s1";
        let cli = parse(line.split_whitespace().map(str::to_string)).unwrap();
        assert_eq!(
            cli,
            Cli {
                command: Command::Once {
                    prompt: "hello".into()
                },
                workspace: Some("/w".into()),
                resume: Some("s1".into()),
                model: Some("p/m".into()),
                approval: Some("read_only".into()),
                profile: None,
                session_id: None,
            }
        );
        // An owner is started with exactly these arguments.
        let line = "serve --resume s1 --workspace /w --profile task";
        let cli = parse(line.split_whitespace().map(str::to_string)).unwrap();
        assert_eq!(
            (cli.command, cli.resume, cli.profile),
            (Command::Serve, Some("s1".into()), Some("task".into()))
        );
    }
}
