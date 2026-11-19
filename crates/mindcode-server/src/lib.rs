//! The agent server: one process owns one session and serves it over ACP to
//! every client that connects to the session's Unix socket. Clients come and
//! go; the session and its task stay.

mod approval;
mod assemble;
mod heartbeat;
mod history;
mod maintenance;
mod owner;
mod projection;
mod service;
mod team;

pub use assemble::{openai_providers, Providers};
pub use history::list_sessions;
pub use maintenance::{delete_session, list_session_records, stop_stored_session, SessionRecord};

use approval::Gate;
use assemble::Assembler;
use mindcode_acp::{create_run_dir, valid_session_id};
use mindcode_config::{Config, Paths, Profile};
use mindcode_log::SessionLog;
use mindcode_session::{Conversation, ConversationStore, Session, SessionConfig};
use mindcode_skill::Skills;
use mindcode_tools::{ExecConfig, ExecManager, SessionEnvironment, Workspace};
use mindcode_trace::TraceWriter;
use owner::Claim;
use serde_json::json;
use service::Hub;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use team::Team;
use tokio::sync::mpsc;
use tokio::task::spawn_local;

pub struct Options {
    pub paths: Paths,
    pub session_id: String,
    pub workspace: PathBuf,
    pub profile: Profile,
    /// Refuse to start unless the session has a stored conversation.
    pub resume: bool,
    /// How long to stay without clients once there is no unfinished task.
    pub vacant: Duration,
    pub providers: Providers,
}

impl Options {
    pub fn new(paths: Paths, session_id: impl Into<String>, workspace: impl Into<PathBuf>) -> Self {
        Self {
            paths,
            session_id: session_id.into(),
            workspace: workspace.into(),
            profile: Profile::Interactive,
            resume: false,
            vacant: Duration::from_secs(10),
            providers: openai_providers(),
        }
    }
}

/// Owns the session until nobody needs it any more. Returns at once when
/// another process already does. Has to run on a `LocalSet`.
pub async fn serve(options: Options) -> Result<(), String> {
    let id = options.session_id.as_str();
    if !valid_session_id(id) {
        return Err(format!("invalid session id {id:?}"));
    }
    let run_dir = options.paths.run();
    let claim = create_run_dir(&run_dir)
        .and_then(|()| Claim::take(&run_dir, id))
        .map_err(|cause| format!("cannot own session {id}: {cause}"))?;
    let Some(claim) = claim else {
        return Ok(());
    };

    let config = Config::load(&options.paths.config_dir).map_err(|error| error.to_string())?;
    let choice = config
        .resolve(None, None)
        .map_err(|error| error.to_string())?;
    let workspace = Workspace::new(&options.workspace)
        .map_err(|cause| format!("cannot use {}: {cause}", options.workspace.display()))?;
    let root = workspace.root().to_path_buf();
    let store = ConversationStore::new(options.paths.conversations());
    let conversation = match store.load(id) {
        Ok(Some(conversation)) => conversation,
        Ok(None) if options.resume => return Err(format!("session {id} not found")),
        Ok(None) => Conversation::new(id, &root),
        Err(cause) => return Err(format!("cannot load session {id}: {cause}")),
    };
    if conversation.workspace != root {
        return Err(format!("session {id} belongs to another workspace"));
    }
    let log = SessionLog::new(options.paths.logs(), id)
        .map_err(|cause| format!("cannot write logs: {cause}"))?;

    let skill_roots = config
        .settings
        .skill_directories
        .iter()
        .map(|path| {
            workspace
                .resolve(path)
                .map_err(|cause| format!("settings.toml: skills.directories: {cause}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (skills, mut problems) = Skills::discover(&skill_roots);
    let (mcp_tools, mcp_problems) = mindcode_mcp::load(&options.paths.mcp()).await;
    problems.extend(mcp_problems);
    for problem in &problems {
        let _ = log.record("extension_problem", json!({"problem": problem}));
    }
    let extensions = json!({"skills": skills.iter().count(), "mcp_tools": mcp_tools.len()});

    let trace = TraceWriter::new(options.paths.traces());
    let limits = assemble::budget(&config.settings, options.profile);
    let (asks, asked) = mpsc::unbounded_channel();
    let (process_updates, processes) = mpsc::channel(64);
    let heartbeat = Arc::new(heartbeat::Heartbeat::load(
        options
            .paths
            .data_dir
            .join("heartbeat")
            .join(format!("{id}.json")),
    )?);
    let assembler = Assembler {
        heartbeat,
        session_id: id.to_string(),
        workspace,
        settings: config.settings.clone(),
        profile: options.profile,
        providers: options.providers,
        approver: Arc::new(Gate(asks)),
        exec: Arc::new(
            ExecManager::new(ExecConfig::default())
                .with_updates(process_updates)
                .with_session_environment(SessionEnvironment {
                    session_id: id.to_string(),
                    config_dir: std::path::absolute(&options.paths.config_dir)
                        .map_err(|error| format!("cannot resolve config directory: {error}"))?,
                    data_dir: std::path::absolute(&options.paths.data_dir)
                        .map_err(|error| format!("cannot resolve data directory: {error}"))?,
                }),
        ),
        skill_roots,
        extra_tools: mcp_tools,
        team: Arc::new(Team::new(
            id,
            root.clone(),
            limits,
            log.clone(),
            trace.clone(),
        )),
    };
    let engine = assembler.engine(&choice, config.approval)?;
    let session = Session::spawn(
        conversation,
        engine,
        SessionConfig {
            agent_id: "main".into(),
            store: Some(store),
        },
    );
    let (snapshot, events) = session
        .attach()
        .await
        .map_err(|error| format!("cannot start session {id}: {error:?}"))?;
    let _ = log.record(
        "owner_started",
        json!({
            "workspace": root.display().to_string(),
            "profile": options.profile.as_str(),
            "messages": snapshot.rollout.len(),
            "extensions": extensions,
        }),
    );
    let hub = Rc::new(Hub::new(
        root,
        session,
        snapshot,
        assembler,
        config,
        choice,
        log,
        trace,
        options.paths.conversations(),
    ));
    let listener = claim
        .listen()
        .map_err(|cause| format!("cannot listen for session {id}: {cause}"))?;
    let pump = spawn_local(service::pump(hub.clone(), events));
    let approvals = spawn_local(service::approvals(hub.clone(), asked));
    let processes = spawn_local(service::processes(hub.clone(), processes));

    let heartbeat = service::heartbeat(hub.clone());
    tokio::pin!(heartbeat);
    let vacated = hub.vacated(options.vacant);
    tokio::pin!(vacated);
    let stopped = hub.stopped();
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    spawn_local(service::connection(hub.clone(), stream));
                }
            }
            _ = &mut vacated => break,
            _ = &mut heartbeat => break,
            _ = &mut stopped => break,
        }
    }
    drop(listener);
    hub.shut_down().await?;
    let _ = pump.await;
    approvals.abort();
    processes.abort();
    claim.release();
    Ok(())
}
