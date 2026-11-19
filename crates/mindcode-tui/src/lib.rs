mod browser;
mod client;
mod clipboard;
mod compaction;
mod diff;
mod heartbeat;
mod history;
mod input;
mod interaction;
mod login;
mod permission;
mod popup;
mod presentation;
mod question;
mod queue;
mod selection;
mod settings;
mod slash;
mod state;
mod view;

use agent_client_protocol as acp;
#[cfg(unix)]
use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyEventKind,
    },
    execute,
};
use futures::StreamExt;
use state::{App, Entry, Phase};
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::mpsc;

pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub workspace: PathBuf,
    pub initial_prompt: Option<String>,
    pub resume_session: Option<String>,
}

#[derive(Default)]
struct TerminalModes {
    restored: AtomicBool,
    #[cfg(unix)]
    enhanced_keyboard: AtomicBool,
}

impl TerminalModes {
    fn restore(&self) -> bool {
        if self.restored.swap(true, Ordering::SeqCst) {
            return false;
        }
        #[cfg(unix)]
        if self.enhanced_keyboard.load(Ordering::SeqCst) {
            let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
        }
        let _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture);
        true
    }
}

struct RestoreTerminal(Arc<TerminalModes>);

impl RestoreTerminal {
    fn new() -> Self {
        let modes = Arc::new(TerminalModes::default());
        let panic_modes = Arc::clone(&modes);
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Keyboard flags belong to the alternate screen; pop before ratatui leaves it.
            panic_modes.restore();
            previous_hook(info);
        }));
        Self(modes)
    }

    fn enable_keyboard(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            // Keep IME commits as text. Reporting every key can replace composed
            // text with its confirmation key; crossterm cannot decode associated text.
            execute!(
                io::stdout(),
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES,
                )
            )?;
            self.0.enhanced_keyboard.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        if self.0.restore() {
            ratatui::restore();
        }
    }
}

pub async fn run(launch: Launch) -> Result<(), Box<dyn std::error::Error>> {
    tokio::task::LocalSet::new()
        .run_until(run_local(Mode::Agent(launch)))
        .await
}

pub async fn demo() -> Result<(), Box<dyn std::error::Error>> {
    run_local(Mode::Demo).await
}

/// Interactive TUI with the same shell as `run`, without an ACP backend.
pub async fn run_without_backend(workspace: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    run_local(Mode::Bare {
        workspace: workspace.display().to_string(),
    })
    .await
}

enum Mode {
    Agent(Launch),
    Demo,
    Bare { workspace: String },
}

async fn run_local(mode: Mode) -> Result<(), Box<dyn std::error::Error>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("The TUI needs an interactive terminal; for piped input use the plain CLI or mindcode acp".into());
    }
    let (launch, demo, label) = match mode {
        Mode::Agent(launch) => {
            let label = launch.workspace.display().to_string();
            (Some(launch), false, label)
        }
        Mode::Demo => (None, true, "demo".to_string()),
        Mode::Bare { workspace } => (None, false, workspace),
    };
    let mut app = App::new(label);
    let mut initial = launch.as_ref().and_then(|l| l.initial_prompt.clone());
    let is_remote = launch.is_some();
    if demo {
        seed_demo(&mut app);
    }
    if !is_remote && !demo {
        app.new_session("local".into(), "not connected".into());
        app.hint = "No ACP backend · messages are only echoed locally".into();
    }
    let mut terminal = ratatui::try_init()?;
    let mut restore = RestoreTerminal::new();
    execute!(io::stdout(), EnableBracketedPaste, EnableMouseCapture)?;
    restore.enable_keyboard()?;
    let (commands, command_rx) = mpsc::channel(16);
    let (events, mut updates) = mpsc::channel(128);
    let (browser_results, mut opened) = mpsc::unbounded_channel();
    let mut browser_task: Option<tokio::task::JoinHandle<()>> = None;
    let worker =
        launch.map(|launch| tokio::task::spawn_local(client::run(launch, command_rx, events)));
    let mut input = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(33));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut connected = is_remote;
    let result: Result<(), Box<dyn std::error::Error>> = async {
        loop {
            tokio::select! {
                Some((request, result)) = opened.recv() => app.login_browser_finished(request, result),
                event = updates.recv(), if connected => match event {
                    Some(client::Event::LoginSupported(supported)) => { app.login_supported = supported; app.sync_slash(); }
                    Some(client::Event::AwaitingLogin) => app.awaiting_login(),
                    Some(client::Event::Login { request, result }) => {
                        if let input::Action::Login(request) = app.login_reply(request, result) {
                            commands.send(client::Command::Login(request)).await?;
                        }
                    }
                    Some(client::Event::LoginConfigured(options)) => app.apply_settings(options),
                    Some(client::Event::Ready { id, model, interactions, load_session, list_sessions, restored, history, config_options, compaction_supported, compaction }) => {
                        app.interactions = interactions;
                        app.list_sessions = list_sessions;
                        app.activate(id, model, load_session, restored, history);
                        app.compaction_supported = compaction_supported;
                        if let Some(status) = compaction { app.compaction_status(status); }
                        app.apply_settings(config_options);
                        if let Some(text) = initial.take() {
                            if app.compacting() {
                                app.editor.set_text(&text);
                                app.hint = "Context compaction is in progress; initial input kept as a draft".into();
                                continue;
                            }
                            commands.send(client::Command::Prompt(text.clone())).await?;
                            app.begin(text);
                        }
                    }
                    Some(client::Event::Permission(permission)) => app.request_permission(*permission),
                    Some(client::Event::PermissionClosed(request)) => app.permission_closed(request),
                    Some(client::Event::Question(question)) => app.request_question(*question),
                    Some(client::Event::Run(run)) => app.set_run(run),
                    Some(client::Event::BackgroundStarted) => app.begin_background(),
                    Some(client::Event::Steered { id, result }) => app.steered(id, result),
                    Some(client::Event::QueuedStarted { id, text }) => app.queued_started(&id, text),
                    Some(client::Event::QueueError { id, error }) => app.queue_error(&id, error),
                    Some(client::Event::Enqueued(id)) => {
                        if app.promote.as_ref() == Some(&id) {
                            app.hint = "Queued · Enter again to send now".into();
                        }
                    },
                    Some(client::Event::Configured { draft, result }) => app.configured(draft, result),
                    Some(client::Event::SessionError(error)) => app.session_error(error),
                    Some(client::Event::Sessions { request, result }) => app.sessions_listed(request, result),
                    Some(client::Event::Update(update)) => app.update(update.update),
                    Some(client::Event::Finished(result)) => app.finish(result),
                    Some(client::Event::Compaction(status)) => app.compaction_status(status),
                    Some(client::Event::Compacted(result)) => app.compacted(result),
                    Some(client::Event::Heartbeat { session_id, result }) => {
                        if app.session_id == session_id { app.heartbeat_reply(result); }
                    }
                    Some(client::Event::Disconnected(message)) => app.disconnect(message),
                    None => {
                        connected = false;
                        if app.phase != Phase::Disconnected { app.disconnect("Agent connection closed".into()); }
                    }
                },
                event = input.next() => {
                    let Some(event) = event else { break; };
                    match event? {
                        Event::Key(key) if key.kind != KeyEventKind::Release => {
                            match app.key(key) {
                                input::Action::Quit => break,
                                input::Action::Cancel => {
                                    if is_remote { let _ = commands.send(client::Command::Cancel).await; }
                                    else { app.finish(Ok(acp::PromptResponse::new(acp::StopReason::Cancelled))); }
                                }
                                input::Action::Prompt(text) => {
                                    if is_remote { commands.send(client::Command::Prompt(text.clone())).await?; }
                                    app.begin(text);
                                    if !is_remote {
                                        app.push(Entry::Assistant(if demo {
                                            "This is a layout demo. Use --tui to connect to a real agent."
                                        } else {
                                            "No ACP backend is connected; messages are not sent to an agent."
                                        }.into()));
                                        app.finish(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)));
                                    }
                                }
                                input::Action::NewSession => {
                                    if is_remote { commands.send(client::Command::NewSession).await?; }
                                    else if demo { app.new_session("demo".into(), "demo model".into()); }
                                    else {
                                        app.new_session("local".into(), "not connected".into());
                                        app.hint = "No ACP backend · messages are only echoed locally".into();
                                    }
                                }
                                input::Action::LoadSession(id) => {
                                    if is_remote { commands.send(client::Command::LoadSession(id)).await?; }
                                    else { app.hint = "No ACP backend; cannot load a session".into(); }
                                }
                                input::Action::ListSessions(request) => {
                                    if is_remote { commands.send(client::Command::ListSessions(request)).await?; }
                                }
                                input::Action::SetConfig { id, value, draft } => {
                                    if is_remote { commands.send(client::Command::SetConfig { id, value, draft }).await?; }
                                    else { app.hint = "No ACP backend; cannot change settings".into(); }
                                }
                                input::Action::Enqueue { id, text } => {
                                    if is_remote { commands.send(client::Command::Enqueue { id, text }).await?; }
                                    else { app.queue_error(&id, "no ACP backend".into()); }
                                }
                                input::Action::SendNow(id) => {
                                    if is_remote { commands.send(client::Command::SendNow(id)).await?; }
                                    else { app.steered(id, Err("no ACP backend".into())); }
                                }
                                input::Action::ResumeQueue => {
                                    if is_remote { commands.send(client::Command::ResumeQueue).await?; }
                                }
                                input::Action::Heartbeat(enabled) => {
                                    if is_remote { commands.send(client::Command::Heartbeat(enabled)).await?; }
                                }
                                input::Action::Compact => {
                                    if is_remote { commands.send(client::Command::Compact).await?; }
                                }
                                input::Action::Login(request) => {
                                    if is_remote { commands.send(client::Command::Login(request)).await?; }
                                }
                                input::Action::None => {},
                            }
                        }
                        Event::Paste(text) => app.paste(&text),
                        Event::Mouse(mouse) => app.mouse(mouse),
                        Event::Resize(_, _) => {
                            app.transcript_area = ratatui::layout::Rect::default();
                            app.popups.clear();
                            app.approval_visible = false;
                            if let Some(menu) = app.stop_menu.as_mut() { menu.visible = false; }
                            if let Some(login) = app.login.as_mut() { login.visible = false; }
                            if let Some(picker) = app.picker.as_mut() { picker.visible = false; }
                            if let Some(picker) = app.history_picker.as_mut() { picker.visible = false; }
                            if let Some(question) = app.questions.front_mut() { question.visible = false; }
                        }
                        _ => {}
                    }
                    if let Some(text) = app.copy_request.take() {
                        app.hint = match clipboard::copy(&text) {
                            Ok(clipboard::Via::System) => format!("Copied {} chars", text.chars().count()),
                            // The terminal does not say whether it took the text.
                            Ok(clipboard::Via::Terminal) => "Sent to the terminal clipboard · if paste is empty, try Shift+drag".into(),
                            Err(error) => format!("Copy failed: {error}"),
                        };
                    }
                }
                _ = tick.tick() => {
                    app.tick();
                    terminal.draw(|frame| view::draw(frame, &mut app))?;
                }
            }
            if let Some(url) = app.login_open_url.take() {
                if let Some(task) = browser_task.take() { task.abort(); }
                let request = app.login_request_id;
                let browser_results = browser_results.clone();
                browser_task = Some(tokio::task::spawn_local(async move {
                    let result = browser::open(&url).await;
                    let _ = browser_results.send((request, result));
                }));
            }
        }
        Ok(())
    }.await;
    if let Some(task) = browser_task {
        task.abort();
    }
    app.permissions.clear();
    app.questions.clear();
    if let Some(worker) = worker {
        app.hint = "Disconnecting…".into();
        let _ = terminal.draw(|frame| view::draw(frame, &mut app));
        let _ = commands.send(client::Command::Shutdown).await;
        // Keep draining notifications during shutdown so bounded channels cannot block cleanup.
        tokio::pin!(worker);
        loop {
            tokio::select! {
                result = &mut worker => { result?; break; },
                Some(_) = updates.recv() => {},
            }
        }
    }
    result
}

fn seed_demo(app: &mut App) {
    app.demo = true;
    app.session_id = "demo".into();
    app.model = "demo model".into();
    app.begin("Analyze this project, then verify the changes.".into());
    app.push(Entry::Assistant(
        "## Inspect the project\nI will read the **configuration and docs** first; independent reads can run at the same time.\n\n```rust\nlet result = agent.run(task).await?;\n```\n\nThen I will run the checks and review the changes.".into(),
    ));
    for (id, title, status) in [
        ("demo-1", "read Cargo.toml", acp::ToolCallStatus::Completed),
        ("demo-2", "read README.md", acp::ToolCallStatus::InProgress),
        ("demo-3", "command cargo test", acp::ToolCallStatus::Pending),
        ("demo-4", "edit src/example.rs", acp::ToolCallStatus::Failed),
    ] {
        let (kind, input, output) = match id {
            "demo-1" => (
                acp::ToolKind::Read,
                serde_json::json!({"path":"Cargo.toml"}),
                serde_json::json!({"content":"[workspace]\nresolver = \"2\""}),
            ),
            "demo-2" => (
                acp::ToolKind::Read,
                serde_json::json!({"path":"README.md"}),
                serde_json::Value::Null,
            ),
            "demo-3" => (
                acp::ToolKind::Execute,
                serde_json::json!({"command":"cargo test"}),
                serde_json::Value::Null,
            ),
            _ => (
                acp::ToolKind::Edit,
                serde_json::json!({"path":"src/example.rs","old_text":"let parallel = 1;\n","new_text":"let parallel = 4;\n"}),
                serde_json::json!({"message":"Demo error: the original text did not match; the file was not changed."}),
            ),
        };
        app.update(acp::SessionUpdate::ToolCall(
            acp::ToolCall::new(id, title)
                .kind(kind)
                .status(status)
                .raw_input(input)
                .raw_output(output),
        ));
    }
    app.hint = "Layout demo · fixed sample · Ctrl+C cancels".into();
}

#[cfg(test)]
mod tests;
