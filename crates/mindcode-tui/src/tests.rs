use super::*;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{backend::TestBackend, Terminal};
use unicode_width::UnicodeWidthStr;

fn screen_text(buffer: &ratatui::buffer::Buffer, width: u16) -> String {
    buffer
        .content()
        .chunks(width as usize)
        .map(|row| {
            let mut text = String::new();
            let mut column = 0;
            while column < row.len() {
                let symbol = row[column].symbol();
                text.push_str(symbol);
                column += symbol.width().max(1);
            }
            text.trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| view::draw(frame, app)).unwrap();
    screen_text(terminal.backend().buffer(), width)
}

fn key(app: &mut App, code: KeyCode) -> input::Action {
    app.key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE))
}

fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
    app.mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    });
}

fn ctrl_c(app: &mut App) -> input::Action {
    app.key(crossterm::event::KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    ))
}

/// Ctrl+C, then the first choice of the menu it opens.
fn cancel(app: &mut App) -> input::Action {
    assert_eq!(ctrl_c(app), input::Action::None);
    render(app, 80, 24);
    key(app, KeyCode::Enter)
}

fn settings_options(model: &str, permission: &str) -> Vec<acp::SessionConfigOption> {
    let models = ["first", "second"]
        .into_iter()
        .map(|model| {
            acp::SessionConfigSelectOption::new(
                serde_json::json!(["fixture", model]).to_string(),
                format!("fixture / {model}"),
            )
            .meta(
                serde_json::json!({"mindcode":{"provider":"fixture","model":model}})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
        })
        .collect::<Vec<_>>();
    let permissions = if permission == "read_only" {
        vec![acp::SessionConfigSelectOption::new("read_only", "只读")]
    } else {
        vec![
            acp::SessionConfigSelectOption::new("ask_user", "逐次审批"),
            acp::SessionConfigSelectOption::new("full_accept", "自动允许"),
            acp::SessionConfigSelectOption::new("read_only", "只读"),
        ]
    };
    vec![
        acp::SessionConfigOption::select(
            "model",
            "模型",
            serde_json::json!(["fixture", model]).to_string(),
            models,
        ),
        acp::SessionConfigOption::select("permissions", "权限", permission.to_owned(), permissions),
    ]
}

#[test]
fn settings_commands_require_capability_and_cannot_be_shadowed_by_remote_commands() {
    let mut app = App::new("workspace".into());
    app.new_session("session".into(), "original".into());
    app.remote_commands = vec![
        acp::AvailableCommand::new("model", "remote"),
        acp::AvailableCommand::new("permissions", "remote"),
    ];
    app.paste("/model fixture second");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.editor.text(), "/model fixture second");
    assert!(app.picker.is_none());
    app.apply_settings(settings_options("first", "ask_user"));
    assert_eq!(
        slash::catalog(false, &app.remote_commands, false, app.command_support())
            .iter()
            .filter(|item| matches!(
                item.command,
                slash::Command::Model | slash::Command::Permissions
            ))
            .count(),
        2
    );
    let input::Action::SetConfig { id, value, draft } = key(&mut app, KeyCode::Enter) else {
        panic!("setting request expected");
    };
    assert_eq!(id, "model");
    assert_eq!(value, serde_json::json!(["fixture", "second"]).to_string());
    assert_eq!(draft, "/model fixture second");
    assert_eq!(app.model, "fixture / first");
    assert_eq!(app.phase, Phase::Connecting);
    assert!(app.entries.is_empty());
}

#[test]
fn model_picker_preserves_history_and_draft_until_confirmed() {
    let mut app = App::new("workspace".into());
    app.new_session("session".into(), "original".into());
    app.push(Entry::User("earlier conversation".into()));
    app.apply_settings(settings_options("first", "ask_user"));
    app.paste("/model");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(render(&mut app, 80, 24).contains("Select model"));
    key(&mut app, KeyCode::Down);
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::None,
        "new selection must be drawn before confirming"
    );
    let screen = render(&mut app, 80, 24);
    assert!(screen
        .lines()
        .any(|line| line.contains('›') && line.contains("fixture / second")));
    let input::Action::SetConfig { draft, .. } = key(&mut app, KeyCode::Enter) else {
        panic!("setting request expected");
    };
    assert_eq!(app.editor.text(), "/model");
    assert_eq!(app.model, "fixture / first");
    app.configured(draft, Ok(settings_options("second", "ask_user")));
    assert_eq!(app.session_id, "session");
    assert_eq!(app.model, "fixture / second");
    assert_eq!(app.entries.len(), 1);
    assert!(app.editor.text().is_empty());
    assert_eq!(app.phase, Phase::Ready);
}

#[test]
fn rejected_settings_and_concurrent_edits_preserve_original_draft() {
    let mut app = App::new("workspace".into());
    app.new_session("session".into(), "original".into());
    app.apply_settings(settings_options("first", "ask_user"));
    app.paste("/permissions full_accept");
    let input::Action::SetConfig { draft, .. } = key(&mut app, KeyCode::Enter) else {
        panic!("setting request expected");
    };
    app.configured(draft.clone(), Err("backend rejected".into()));
    assert_eq!(app.setting("permissions").unwrap().current, "ask_user");
    assert_eq!(app.editor.text(), draft);
    let input::Action::SetConfig { draft, .. } = key(&mut app, KeyCode::Enter) else {
        panic!("setting request expected");
    };
    app.editor.set_text("next task typed while waiting");
    app.configured(draft, Ok(settings_options("first", "full_accept")));
    assert_eq!(app.editor.text(), "next task typed while waiting");
    assert_eq!(app.permission_mode(), "自动允许");
}

#[test]
fn permission_picker_is_concise_and_never_changes_busy_or_read_only_session() {
    let mut app = App::new("workspace".into());
    app.new_session("session".into(), "original".into());
    app.apply_settings(settings_options("first", "ask_user"));
    app.paste("/permissions");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Down);
    let screen = render(&mut app, 80, 24);
    assert!(
        screen.contains("Permissions")
            && screen.contains("ask_user")
            && screen.contains("full_accept")
            && screen.contains("read_only")
    );
    assert!(!screen.contains("Writes, commands") && !screen.contains("自动允许"));
    assert!(app
        .setting("permissions")
        .unwrap()
        .choices
        .iter()
        .all(|c| c.description.is_empty()));
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        assert_eq!(
            app.key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                kind
            )),
            input::Action::None
        );
    }
    assert_eq!(
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
        input::Action::None
    );
    app.phase = Phase::Running;
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(app.pending_setting.is_none());
    key(&mut app, KeyCode::Esc);
    assert_eq!(app.editor.text(), "/permissions");
    app.phase = Phase::Ready;
    app.apply_settings(settings_options("first", "read_only"));
    app.editor.set_text("/permissions full_accept");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.setting("permissions").unwrap().current, "read_only");
    assert!(app.pending_setting.is_none());
}

#[test]
fn delayed_setting_and_session_errors_do_not_end_a_background_turn() {
    let mut app = App::new("workspace".into());
    app.new_session("session".into(), "original".into());
    app.interactions = true;
    app.apply_settings(settings_options("first", "ask_user"));
    app.paste("/permissions full_accept");
    let input::Action::SetConfig { draft, .. } = key(&mut app, KeyCode::Enter) else {
        panic!("setting request expected");
    };
    app.editor.set_text("next task draft");
    app.begin_background();
    app.set_run(Some(crate::interaction::RunIdentity {
        task_id: "task".into(),
        run_number: 2,
    }));
    app.configured(draft, Err("session is busy".into()));
    app.session_error("load rejected".into());
    assert_eq!(app.phase, Phase::Running);
    assert!(app.can_steer());
    assert_eq!(app.editor.text(), "next task draft");
    assert!(app.entries.is_empty());
}

#[test]
fn settings_picker_scales_and_requires_full_selected_description_before_confirmation() {
    let mut app = App::new("workspace".into());
    app.new_session("session".into(), "original".into());
    let options = (0..512)
        .map(|index| {
            acp::SessionConfigSelectOption::new(format!("model-{index}"), format!("Model {index}"))
        })
        .collect::<Vec<_>>();
    app.apply_settings(vec![acp::SessionConfigOption::select(
        "model",
        "模型",
        "model-511",
        options,
    )]);
    app.paste("/model");
    key(&mut app, KeyCode::Enter);
    assert!(render(&mut app, 40, 12).contains("✓ Model 511"));
    assert_eq!(app.picker.as_ref().unwrap().selected, 511);
    key(&mut app, KeyCode::Esc);
    app.clear_editor();
    app.apply_settings(settings_options("first", "ask_user"));
    app.paste("/permissions");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Down);
    render(&mut app, 12, 6);
    assert!(!app.picker.as_ref().unwrap().visible);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    render(&mut app, 80, 24);
    assert!(app.picker.as_ref().unwrap().visible);
}

#[cfg(unix)]
#[test]
fn panic_unwind_restores_keyboard_once_before_prior_hook_leaves_alternate_screen() {
    const CHILD: &str = "MINDCODE_TEST_TERMINAL_PANIC";
    if std::env::var_os(CHILD).is_some() {
        std::panic::set_hook(Box::new(|_| {
            crossterm::execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen)
                .unwrap();
        }));
        let mut restore = RestoreTerminal::new();
        crossterm::execute!(std::io::stdout(), EnableMouseCapture).unwrap();
        restore.enable_keyboard().unwrap();
        panic!("exercise terminal panic cleanup");
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::panic_unwind_restores_keyboard_once_before_prior_hook_leaves_alternate_screen",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let bytes = String::from_utf8_lossy(&output.stdout);
    assert_eq!(bytes.matches("\x1b[>3u").count(), 1, "{bytes:?}");
    assert_eq!(bytes.matches("\x1b[<1u").count(), 1, "{bytes:?}");
    assert_eq!(bytes.matches("\x1b[?1049l").count(), 1, "{bytes:?}");
    let pop = bytes.find("\x1b[<1u").unwrap();
    let paste = bytes.find("\x1b[?2004l").unwrap();
    for mode in [1000, 1002, 1003, 1006, 1015] {
        assert_eq!(bytes.matches(&format!("\x1b[?{mode}h")).count(), 1);
        assert_eq!(bytes.matches(&format!("\x1b[?{mode}l")).count(), 1);
    }
    let mouse = bytes.find("\x1b[?1006l").unwrap();
    let leave = bytes.find("\x1b[?1049l").unwrap();
    assert!(pop < paste && paste < mouse && mouse < leave, "{bytes:?}");
}

#[test]
fn slash_filters_completes_executes_and_restores_focus() {
    let mut app = App::new("test".into());
    app.phase = Phase::Ready;
    key(&mut app, KeyCode::Char('/'));
    assert_eq!(app.slash.matches.len(), 5);
    key(&mut app, KeyCode::Down);
    assert_eq!(app.slash.matches[app.slash.selected].name, "new");
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.editor.text(), "/new ");
    assert_eq!(app.editor.cursor(), app.editor.text().len());
    assert!(!app.slash.open && !app.transcript_focus);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::NewSession);
    assert_eq!(app.phase, Phase::Connecting);
    app.new_session("new-id".into(), "model".into());
    app.paste("/he");
    assert_eq!(app.slash.matches[0].name, "help");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.dialog.as_ref().unwrap().title, "Commands and keys");
    app.paste("ignored");
    key(&mut app, KeyCode::Char('x'));
    assert!(app.editor.text().is_empty());
    key(&mut app, KeyCode::Esc);
    assert!(app.dialog.is_none());
    app.paste("/unknown");
    assert!(app.slash.matches.is_empty());
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.editor.text(), "/unknown");
    assert!(app.hint.contains("Unknown command"));
    key(&mut app, KeyCode::Esc);
    assert!(!app.slash.open);
    key(&mut app, KeyCode::Backspace);
    assert!(app.slash.open);
}

#[test]
fn escape_dismisses_slash_without_cancelling_and_new_session_keeps_draft() {
    let mut app = App::new("test".into());
    app.begin("run".into());
    app.paste("/");
    assert_eq!(key(&mut app, KeyCode::Esc), input::Action::None);
    assert_eq!(app.phase, Phase::Running);
    assert!(!app.slash.open);
    assert_eq!(app.editor.text(), "/");
    key(&mut app, KeyCode::Backspace);
    key(&mut app, KeyCode::Char('/'));
    assert!(app.slash.open);
    key(&mut app, KeyCode::Esc);
    assert_eq!(cancel(&mut app), input::Action::Cancel);
    assert_eq!(app.phase, Phase::Cancelling);
    app.clear_editor();
    app.paste("/clear");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.editor.text(), "/clear");
    app.finish(Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)));
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::NewSession);
    assert!(
        !app.entries.is_empty(),
        "keep history until Agent acknowledges new session"
    );
    app.paste("新会话连接时输入的草稿");
    app.new_session("second".into(), "test-model".into());
    assert!(app.entries.is_empty());
    assert_eq!(app.editor.text(), "新会话连接时输入的草稿");
    app.clear_editor();
    app.paste("/status unexpected");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(app.dialog.is_none());
    assert!(app.hint.starts_with("Usage"));
}

#[test]
fn cancel_reaches_running_turn_through_overlays_and_is_sent_once() {
    for overlay in ["slash", "dialog"] {
        let mut app = App::new("test".into());
        app.begin("run".into());
        app.paste(if overlay == "slash" {
            "/"
        } else {
            "保留草稿"
        });
        if overlay == "dialog" {
            app.dialog = Some(state::Dialog {
                title: "当前会话".into(),
                text: "状态".into(),
                scroll: 0,
            });
        }
        let draft = app.editor.text().to_owned();
        assert_eq!(cancel(&mut app), input::Action::Cancel, "{overlay}");
        assert_eq!(app.phase, Phase::Cancelling);
        assert!(!app.slash.open && app.dialog.is_none());
        assert_eq!(app.editor.text(), draft);
        assert_eq!(ctrl_c(&mut app), input::Action::None);
        app.clear_editor();
        app.paste("/cancel");
        assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
        assert_eq!(app.phase, Phase::Cancelling);
    }
}

#[test]
fn enter_while_connecting_cancelling_or_disconnected_keeps_the_draft() {
    for phase in [Phase::Connecting, Phase::Cancelling, Phase::Disconnected] {
        let mut app = App::new("test".into());
        app.phase = phase;
        app.paste("下一步草稿 🦀");
        assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
        assert_eq!(app.editor.text(), "下一步草稿 🦀");
        assert!(app.hint.contains("not sent"), "{phase:?}: {}", app.hint);
        assert!(!render(&mut app, 80, 24).contains("Enter:send"));
    }
}

#[test]
fn escape_returns_from_transcript_without_changing_draft_or_scroll() {
    let mut app = App::new("test".into());
    for index in 0..20 {
        app.push(Entry::Assistant(format!("历史 {index}")));
    }
    app.paste("未发送草稿");
    render(&mut app, 40, 12);
    key(&mut app, KeyCode::Tab);
    render(&mut app, 40, 12);
    key(&mut app, KeyCode::PageUp);
    let scroll = app.scroll;
    assert!(app.transcript_focus);
    assert!(render(&mut app, 40, 12).contains("0K / 256K (0%)"));
    key(&mut app, KeyCode::Esc);
    assert!(!app.transcript_focus);
    assert_eq!(app.editor.text(), "未发送草稿");
    assert_eq!(app.scroll, scroll);
    assert!(!app.follow);
}

#[test]
fn agent_commands_are_advertised_completed_and_sent_with_arguments() {
    let mut app = App::new("test".into());
    app.phase = Phase::Ready;
    app.update(acp::SessionUpdate::AvailableCommandsUpdate(
        acp::AvailableCommandsUpdate::new(vec![
            acp::AvailableCommand::new("review", "审查代码").input(
                acp::AvailableCommandInput::Unstructured(acp::UnstructuredCommandInput::new(
                    "输入文件路径",
                )),
            ),
            acp::AvailableCommand::new("help", "cannot override local help"),
            acp::AvailableCommand::new("clear", "cannot override alias"),
            acp::AvailableCommand::new("bad name", "invalid"),
        ]),
    ));
    app.paste("/rev");
    assert_eq!(app.slash.matches.len(), 1);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.editor.text(), "/review ");
    assert_eq!(app.editor.cursor(), app.editor.text().len());
    assert_eq!(app.hint, "输入文件路径");
    app.paste("src/中文.rs");
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::Prompt("/review src/中文.rs".into())
    );
    let catalog = slash::catalog(false, &app.remote_commands, true, slash::Support::default());
    assert_eq!(
        catalog
            .iter()
            .filter(|i| i.command == slash::Command::Remote)
            .count(),
        1
    );
    assert!(slash::Slash::invocation("/approval", false, &[], slash::Support::default()).is_none());
    assert_eq!(
        slash::Slash::invocation("/quit", false, &[], slash::Support::default())
            .unwrap()
            .0
            .command,
        slash::Command::Exit
    );
    app.new_session("new".into(), "model".into());
    assert!(app.remote_commands.is_empty());
}

fn permission_request(id: &str) -> acp::RequestPermissionRequest {
    acp::RequestPermissionRequest::new(
        "session",
        acp::ToolCallUpdate::new(
            id.to_owned(),
            acp::ToolCallUpdateFields::new()
                .title("运行 cargo test")
                .raw_input(serde_json::json!({"command":"cargo test"})),
        ),
        vec![
            acp::PermissionOption::new("deny", "拒绝这一次", acp::PermissionOptionKind::RejectOnce),
            acp::PermissionOption::new("once", "允许这一次", acp::PermissionOptionKind::AllowOnce),
            acp::PermissionOption::new(
                "always",
                "允许本会话",
                acp::PermissionOptionKind::AllowAlways,
            ),
        ],
    )
}

fn enqueue_permission(
    app: &mut App,
    id: &str,
) -> tokio::sync::oneshot::Receiver<acp::RequestPermissionOutcome> {
    let (send, receive) = tokio::sync::oneshot::channel();
    app.request_permission(permission::Permission::new(permission_request(id), send));
    receive
}

#[test]
fn approvals_keep_draft_queue_order_and_return_exact_selected_ids() {
    let mut app = App::new("test".into());
    app.begin("run".into());
    app.paste("保留草稿 🦀");
    let mut one = enqueue_permission(&mut app, "one");
    let mut two = enqueue_permission(&mut app, "two");
    assert_eq!(app.permissions.front().unwrap().selected, 1);
    key(&mut app, KeyCode::Enter);
    assert!(
        one.try_recv().is_err(),
        "do not approve before the first paint"
    );
    let screen = render(&mut app, 80, 24);
    assert!(
        screen.contains("2 pending") && screen.contains("$ cargo test"),
        "{screen}"
    );
    app.paste("ignored");
    key(&mut app, KeyCode::Char('x'));
    assert_eq!(app.editor.text(), "保留草稿 🦀");
    key(&mut app, KeyCode::Enter);
    assert!(
        matches!(one.try_recv().unwrap(), acp::RequestPermissionOutcome::Selected(s) if s.option_id.to_string() == "once")
    );
    assert_eq!(app.permissions.len(), 1);
    key(&mut app, KeyCode::Char('1'));
    assert!(two.try_recv().is_err(), "next request also needs a paint");
    render(&mut app, 40, 12);
    key(&mut app, KeyCode::Char('1'));
    assert!(two.try_recv().is_err(), "number keys only select an option");
    key(&mut app, KeyCode::Enter);
    assert!(two.try_recv().is_err(), "the new selection needs a paint");
    render(&mut app, 40, 12);
    key(&mut app, KeyCode::Enter);
    assert!(
        matches!(two.try_recv().unwrap(), acp::RequestPermissionOutcome::Selected(s) if s.option_id.to_string() == "deny")
    );
    assert!(app.permissions.is_empty());
    assert_eq!(app.editor.text(), "保留草稿 🦀");
}

#[test]
fn approval_cancel_finish_disconnect_and_small_viewport_never_allow_silently() {
    let mut app = App::new("test".into());
    app.begin("run".into());
    let mut one = enqueue_permission(&mut app, "one");
    for (w, h) in [(1, 1), (20, 6), (24, 8), (31, 10), (80, 9)] {
        render(&mut app, w, h);
        key(&mut app, KeyCode::Enter);
        assert!(one.try_recv().is_err());
    }
    key(&mut app, KeyCode::Esc);
    assert_eq!(
        one.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Cancelled
    );
    let mut two = enqueue_permission(&mut app, "two");
    let mut three = enqueue_permission(&mut app, "three");
    assert_eq!(cancel(&mut app), input::Action::Cancel);
    for response in [&mut two, &mut three] {
        assert_eq!(
            response.try_recv().unwrap(),
            acp::RequestPermissionOutcome::Cancelled
        );
    }
    let mut late = enqueue_permission(&mut app, "late");
    assert_eq!(
        late.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Cancelled
    );
    for disconnected in [false, true] {
        app.begin("again".into());
        let mut pending = enqueue_permission(&mut app, "end");
        if disconnected {
            app.disconnect("closed".into());
        } else {
            app.finish(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)));
        }
        assert_eq!(
            pending.try_recv().unwrap(),
            acp::RequestPermissionOutcome::Cancelled
        );
    }
}

#[test]
fn expired_front_approval_cannot_confirm_the_next_request_before_paint() {
    let mut app = App::new("test".into());
    app.begin("run".into());
    let first = enqueue_permission(&mut app, "first");
    let mut second = enqueue_permission(&mut app, "second");
    render(&mut app, 80, 24);
    drop(first);
    key(&mut app, KeyCode::Enter);
    assert!(second.try_recv().is_err());
    render(&mut app, 80, 24);
    key(&mut app, KeyCode::Enter);
    assert!(matches!(
        second.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Selected(_)
    ));
}

#[test]
fn approval_requires_fresh_unmodified_enter_after_selection_and_paint() {
    let mut app = App::new("test".into());
    app.begin("run".into());
    let mut first = enqueue_permission(&mut app, "first");
    let mut second = enqueue_permission(&mut app, "second");
    render(&mut app, 80, 24);
    key(&mut app, KeyCode::Char('3'));
    assert_eq!(app.permissions.front().unwrap().selected, 2);
    assert!(first.try_recv().is_err());
    key(&mut app, KeyCode::Enter);
    assert!(
        first.try_recv().is_err(),
        "the selected scope must be painted first"
    );
    render(&mut app, 80, 24);
    for modifiers in [
        KeyModifiers::ALT,
        KeyModifiers::SHIFT,
        KeyModifiers::CONTROL,
    ] {
        app.key(KeyEvent::new(KeyCode::Enter, modifiers));
        assert!(first.try_recv().is_err());
    }
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        app.key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            kind,
        ));
        assert!(first.try_recv().is_err());
    }
    key(&mut app, KeyCode::Enter);
    assert!(
        matches!(first.try_recv().unwrap(), acp::RequestPermissionOutcome::Selected(s)
        if s.option_id.to_string() == "always")
    );
    key(&mut app, KeyCode::Enter);
    assert!(
        second.try_recv().is_err(),
        "next request needs its own paint"
    );
    render(&mut app, 80, 24);
    app.key(KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert!(
        second.try_recv().is_err(),
        "holding Enter cannot approve the next request"
    );
    key(&mut app, KeyCode::Enter);
    assert!(
        matches!(second.try_recv().unwrap(), acp::RequestPermissionOutcome::Selected(s)
        if s.option_id.to_string() == "once")
    );
}

#[test]
fn approval_short_viewports_keep_every_option_reachable_and_full_scope_readable() {
    let mut app = App::new("test".into());
    app.begin("run".into());
    app.paste("审批结束后继续这份草稿");
    let mut request = permission_request("many");
    request.options = (0..12)
        .map(|index| {
            acp::PermissionOption::new(
                format!("scope-{index}"),
                if index == 11 {
                    format!(
                        "最后一项：{}授权终点",
                        "仅允许当前工作区内的编辑，".repeat(8)
                    )
                } else {
                    format!("范围 {index}：仅允许本次")
                },
                acp::PermissionOptionKind::AllowOnce,
            )
        })
        .collect();
    let (send, mut receive) = tokio::sync::oneshot::channel();
    app.request_permission(permission::Permission::new(request, send));
    let roomy = render(&mut app, 80, 24);
    assert!(
        roomy.contains("审批结束后继续这份草稿") && roomy.contains("approval first"),
        "{roomy}"
    );
    for index in 0..12 {
        let screen = render(&mut app, 32, 10);
        assert_eq!(app.permissions.front().unwrap().selected, index);
        let label = if index == 11 {
            "最后一项".to_owned()
        } else {
            format!("范围 {index}")
        };
        assert!(screen.contains(&label), "{screen}");
        if index < 11 {
            key(&mut app, KeyCode::Down);
        }
    }
    key(&mut app, KeyCode::Tab);
    let mut seen = String::new();
    for _ in 0..20 {
        seen.push_str(&render(&mut app, 40, 12));
        key(&mut app, KeyCode::PageDown);
    }
    assert!(
        seen.contains("授权终点"),
        "the full selected scope must be scrollable"
    );
    assert_eq!(app.editor.text(), "审批结束后继续这份草稿");
    assert!(receive.try_recv().is_err());
    key(&mut app, KeyCode::Enter);
    assert!(
        matches!(receive.try_recv().unwrap(), acp::RequestPermissionOutcome::Selected(s)
        if s.option_id.to_string() == "scope-11")
    );
}

#[test]
fn startup_and_message_chrome_use_real_commands_and_full_width_user_background() {
    let mut app = App::new("/workspace/mindcode".into());
    app.new_session("session".into(), "fixture-model".into());
    let welcome = render(&mut app, 80, 24);
    assert!(
        welcome.contains(concat!("MindCode ", env!("CARGO_PKG_VERSION")))
            && welcome.contains("/help")
            && welcome.contains("/status")
    );
    assert!(!welcome.contains("/resume") && !welcome.contains("/model"));
    assert!(welcome.contains("0K / 256K (0%)"));
    assert!(!welcome.contains("Enter:send") && !welcome.contains("Alt+Enter:newline"));
    for (used, size, expected) in [
        (65_596, 262_144, "64.1K / 256K (25%)"),
        (32_768, 131_072, "32K / 128K (25%)"),
    ] {
        app.update(acp::SessionUpdate::UsageUpdate(acp::UsageUpdate::new(
            used, size,
        )));
        for width in [24, 40, 80, 120] {
            let screen = render(&mut app, width, 24);
            let footer = screen.lines().find(|line| line.contains(expected)).unwrap();
            assert_eq!(footer.trim(), expected);
            let padding = if width < 60 { 1 } else { 2 };
            assert_eq!(footer.len(), usize::from(width - padding));
        }
        assert!(app.entries.is_empty());
    }
    for mode in ["ask_user", "full_accept", "read_only"] {
        app.apply_settings(settings_options("first", mode));
        let screen = render(&mut app, 80, 24);
        let footer = screen
            .lines()
            .find(|line| line.contains("32K / 128K"))
            .unwrap();
        assert_eq!(footer.trim(), format!("{mode}  32K / 128K (25%)"));
        assert_eq!(footer.len(), 78);
        assert!(render(&mut app, 24, 12).contains("32K / 128K (25%)"));
    }
    app.new_session("session".into(), "fixture-model".into());
    assert!(render(&mut app, 80, 24).contains("0K / 256K (0%)"));
    app.begin("用户消息".into());
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer();
    let screen = screen_text(buffer, 80);
    let user_row = screen
        .lines()
        .position(|line| line.contains("用户消息"))
        .unwrap() as u16;
    let theme = crate::presentation::theme::Theme::current();
    for row in user_row - 1..=user_row + 1 {
        let mut x = 2;
        while x < 77 {
            let cell = &buffer[(x, row)];
            assert_eq!(cell.bg, theme.bg_light);
            x += cell.symbol().width().max(1) as u16;
        }
    }
    assert!(screen
        .lines()
        .nth(user_row as usize - 1)
        .unwrap()
        .trim()
        .is_empty());
    assert!(screen
        .lines()
        .nth(user_row as usize + 1)
        .unwrap()
        .trim()
        .is_empty());
    assert!(screen
        .lines()
        .nth(1)
        .unwrap()
        .starts_with("  /workspace/mindcode"));
    let model_line = screen
        .lines()
        .find(|line| line.contains("fixture-model"))
        .unwrap();
    assert!(
        model_line.find("fixture-model").unwrap() > 40,
        "{model_line}"
    );
}

#[test]
fn approval_details_expand_scroll_and_queued_request_limit_cancels_excess() {
    let mut app = App::new("test".into());
    app.begin("run".into());
    let mut request = permission_request("long");
    request.tool_call.fields.raw_input = Some(
        serde_json::json!({"command": (0..50).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n")}),
    );
    let (send, receive) = tokio::sync::oneshot::channel();
    app.request_permission(permission::Permission::new(request, send));
    render(&mut app, 80, 24);
    key(&mut app, KeyCode::Tab);
    assert!(app.permissions.front().unwrap().expanded);
    key(&mut app, KeyCode::PageDown);
    assert!(render(&mut app, 80, 24).contains("line 5"));
    let mut queued = vec![receive];
    for index in 1..16 {
        queued.push(enqueue_permission(&mut app, &format!("queued-{index}")));
    }
    let mut excess = enqueue_permission(&mut app, "excess");
    assert_eq!(
        excess.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Cancelled
    );
    assert_eq!(app.permissions.len(), 16);
    drop(queued);
    render(&mut app, 80, 24);
    assert!(app.permissions.is_empty());
}

#[test]
fn layout_keeps_prompt_and_footer_at_supported_sizes() {
    for (width, height) in [(80, 24), (120, 40), (40, 12)] {
        let mut app = App::new("/workspace/中文项目".into());
        seed_demo(&mut app);
        app.editor.insert_str("中文输入 🦀\n第二行");
        let screen = render(&mut app, width, height);
        assert!(screen.contains("Connected"), "{screen}");
        assert!(screen.contains("中文输入"), "{screen}");
        assert!(
            screen
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap()
                .contains("0K / 256K (0%)"),
            "{screen}"
        );
        assert!(app.viewport_height > 0);
    }
}

#[test]
fn concurrent_updates_keep_call_order_and_apply_partial_fields() {
    let mut app = App::new("test".into());
    for id in ["one", "two"] {
        app.update(acp::SessionUpdate::ToolCall(acp::ToolCall::new(id, id)));
    }
    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "two",
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::Completed),
        ),
    ));
    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "one",
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::InProgress),
        ),
    ));
    let Entry::Tool(one) = &app.entries[0] else {
        panic!()
    };
    let Entry::Tool(two) = &app.entries[1] else {
        panic!()
    };
    assert_eq!(
        (&*one.title, one.status),
        ("one", acp::ToolCallStatus::InProgress)
    );
    assert_eq!(
        (&*two.title, two.status),
        ("two", acp::ToolCallStatus::Completed)
    );
    app.selected = 1;
    app.expand(Some(true));
    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "two",
            acp::ToolCallUpdateFields::new().raw_output(serde_json::json!({"text":"done"})),
        ),
    ));
    let Entry::Tool(two) = &app.entries[1] else {
        panic!()
    };
    assert!(two.expanded && two.output.contains("done"));
    assert_eq!(two.status, acp::ToolCallStatus::Completed);
}

#[test]
fn floating_cards_keep_the_transcript_layout_and_scroll_position() {
    for (width, height) in [(120, 40), (80, 24), (40, 12), (24, 8)] {
        let mut app = interactive_app();
        for index in 0..40 {
            app.push(Entry::Assistant(format!("消息 {index}")));
        }
        app.paste("第一行草稿\n第二行草稿\n第三行草稿");
        render(&mut app, width, height);
        app.page(false);
        render(&mut app, width, height);
        let before = (app.transcript_area, app.viewport_height, app.scroll);
        let draft = app.editor.text().to_string();
        let _permission = enqueue_permission(&mut app, "write");
        for expanded in [false, true, false] {
            app.permissions.front_mut().unwrap().expanded = expanded;
            render(&mut app, width, height);
            assert_eq!(
                (app.transcript_area, app.viewport_height, app.scroll),
                before
            );
        }
        key(&mut app, KeyCode::Esc);
        render(&mut app, width, height);
        assert_eq!(
            (app.transcript_area, app.viewport_height, app.scroll),
            before
        );
        let _answer = enqueue_question(&mut app, "确认范围？");
        for text in ["简短回答", "回答\n".repeat(12).as_str()] {
            app.questions.front_mut().unwrap().editor.set_text(text);
            render(&mut app, width, height);
            assert_eq!(
                (app.transcript_area, app.viewport_height, app.scroll),
                before
            );
        }
        key(&mut app, KeyCode::Esc);
        render(&mut app, width, height);
        assert_eq!(
            (app.transcript_area, app.viewport_height, app.scroll),
            before
        );
        assert_eq!(app.editor.text(), draft);
        assert!(!app.follow);
    }
}

#[test]
fn question_and_approval_cards_align_above_the_prompt_and_fit_their_content() {
    use crate::presentation::chrome::AgentViewLayout;
    use ratatui::layout::Rect;

    for (width, height) in [(120, 40), (80, 24), (60, 18)] {
        let prompt = AgentViewLayout::compute(Rect::new(0, 0, width, height), 1).prompt;
        for approval in [false, true] {
            let mut widths = Vec::new();
            for label in ["当前组件", "更长的选项标题，用于核对浮层是否随内容增加宽度"]
            {
                let mut app = interactive_app();
                app.paste("保留主输入草稿");
                let (send_question, _question) = tokio::sync::oneshot::channel();
                let (send_permission, _permission) = tokio::sync::oneshot::channel();
                if approval {
                    let mut request = permission_request("write");
                    request.options[0].name = label.into();
                    app.request_permission(permission::Permission::new(request, send_permission));
                } else {
                    app.request_question(
                        interaction::Question::new(
                            app.run.clone().unwrap(),
                            "完整问题正文".repeat(20),
                            send_question,
                        )
                        .with_options(vec![interaction::QuestionOption {
                            label: label.into(),
                            description: "长说明留在消息区".repeat(20),
                        }]),
                    );
                    app.reopen_question();
                }
                let screen = render(&mut app, width, height);
                let popup = app.popups.last().unwrap();
                assert_eq!(popup.area.x, prompt.x);
                assert_eq!(popup.area.bottom() + 1, prompt.y);
                assert!(popup.area.width <= prompt.width);
                assert!(screen.contains("保留主输入草稿"), "{screen}");
                widths.push(popup.area.width);
                if approval {
                    key(&mut app, KeyCode::Tab);
                    render(&mut app, width, height);
                    let expanded = app.popups.last().unwrap();
                    assert_eq!(expanded.area.x, prompt.x);
                    assert_eq!(expanded.area.bottom() + 1, prompt.y);
                }
            }
            assert!(widths[0] < widths[1], "{widths:?}");
        }
    }
}

#[test]
fn scrolling_stays_put_when_new_events_arrive_and_resize_is_safe() {
    let mut app = App::new("test".into());
    for i in 0..40 {
        app.push(Entry::Assistant(format!("回答 {i}")));
    }
    render(&mut app, 80, 24);
    app.page(false);
    let before = app.scroll;
    app.push(Entry::Assistant("新回答".into()));
    render(&mut app, 80, 24);
    assert_eq!(app.scroll, before);
    assert!(app.unread && !app.follow);
    for (w, h) in [(20, 6), (40, 12), (120, 40), (80, 24)] {
        render(&mut app, w, h);
    }
    app.follow = true;
    let screen = render(&mut app, 80, 24);
    assert!(screen.contains("新回答"));
}

#[test]
fn mouse_wheel_scrolls_history_and_follows_again_without_changing_the_draft() {
    for phase in [Phase::Ready, Phase::Running] {
        for focused in [false, true] {
            let mut app = App::new("test".into());
            app.phase = phase;
            for index in 0..40 {
                app.push(Entry::Assistant(format!("历史消息 {index}")));
            }
            app.paste("草稿 draft 🦀");
            app.editor.set_cursor(0);
            app.transcript_focus = focused;
            app.selected = app.entries.len() - 1;
            render(&mut app, 80, 24);
            let area = app.transcript_area;
            let bottom = app.scroll;
            let selected = app.selected;
            app.reveal_selection = true;

            mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
            assert_eq!(app.scroll, bottom - 3);
            assert!(!app.follow && !app.reveal_selection);
            assert_eq!(app.transcript_focus, focused);
            assert_eq!(app.selected, selected);
            assert_eq!(app.editor.text(), "草稿 draft 🦀");
            assert_eq!(app.editor.cursor(), 0);

            let before = app.scroll;
            app.push(Entry::Assistant("滚动时到达的新消息".into()));
            render(&mut app, 80, 24);
            assert_eq!(app.scroll, before);
            assert!(app.unread);
            for _ in 0..100 {
                mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
            }
            assert_eq!(app.scroll, 0);
            for _ in 0..100 {
                mouse(&mut app, MouseEventKind::ScrollDown, area.x, area.y);
            }
            assert_eq!(app.scroll, app.rendered.len() - app.viewport_height);
            assert!(app.follow && !app.unread);
            app.push(Entry::Assistant("恢复跟随后到达的新消息".into()));
            assert!(render(&mut app, 80, 24).contains("恢复跟随后到达的新消息"));
            assert_eq!(app.editor.text(), "草稿 draft 🦀");
            assert_eq!(app.editor.cursor(), 0);
        }
    }
}

#[test]
fn mouse_wheel_ignores_other_regions_buttons_and_unpainted_panels() {
    let mut app = interactive_app();
    for index in 0..40 {
        app.push(Entry::Assistant(format!("历史消息 {index}")));
    }
    render(&mut app, 80, 24);
    let area = app.transcript_area;
    let bottom = app.scroll;
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Moved,
        MouseEventKind::ScrollLeft,
        MouseEventKind::ScrollRight,
    ] {
        mouse(&mut app, kind, area.x, area.y);
        assert_eq!(app.scroll, bottom);
    }
    for (column, row) in [
        (area.x - 1, area.y),
        (area.right(), area.y),
        (area.x, area.y - 1),
        (area.x, area.bottom()),
    ] {
        mouse(&mut app, MouseEventKind::ScrollUp, column, row);
        assert_eq!(app.scroll, bottom);
    }
    assert!(app.follow);

    app.dialog = Some(state::Dialog {
        title: "帮助".into(),
        text: "说明".into(),
        scroll: 0,
    });
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, bottom);
    app.dialog = None;
    app.picker = Some(settings::Picker {
        id: "model".into(),
        selected: 0,
        query: String::new(),
        visible: true,
    });
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, bottom);
    app.picker = None;
    app.paste("/");
    assert!(app.slash.open);
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, bottom);
    app.clear_editor();
    let mut answer = enqueue_question(&mut app, "确认范围？");
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, bottom);
    assert!(answer.try_recv().is_err());
}

#[test]
fn floating_panels_route_wheel_between_the_panel_and_history() {
    for (width, height) in [(80, 24), (120, 40)] {
        for kind in [
            popup::Kind::Dialog,
            popup::Kind::Settings,
            popup::Kind::Slash,
        ] {
            let mut app = interactive_app();
            app.phase = Phase::Ready;
            app.apply_settings(settings_options("first", "ask_user"));
            for index in 0..40 {
                app.push(Entry::Assistant(format!("消息 {index}")));
            }
            app.paste(if kind == popup::Kind::Slash {
                "/"
            } else {
                "保留草稿"
            });
            match kind {
                popup::Kind::Dialog => {
                    app.dialog = Some(state::Dialog {
                        title: "详情".into(),
                        text: "内容\n".repeat(80),
                        scroll: 0,
                    })
                }
                popup::Kind::Settings => {
                    app.settings_command("model", "");
                }
                _ => {}
            }
            render(&mut app, width, height);
            let area = app.transcript_area;
            let popup = *app.popups.last().unwrap();
            assert_eq!(popup.kind, kind);
            if kind == popup::Kind::Dialog {
                let prompt = crate::presentation::chrome::AgentViewLayout::compute(
                    ratatui::layout::Rect::new(0, 0, width, height),
                    1,
                )
                .prompt;
                assert_eq!(popup.area.x, prompt.x);
                assert_eq!(popup.area.bottom() + 1, prompt.y);
                assert!(render(&mut app, width, height).contains("保留草稿"));
            }
            assert!(!popup.area.contains((area.x, area.y).into()));
            let before = app.scroll;
            let draft = app.editor.text().to_string();
            let cursor = app.editor.cursor();
            let focused = app.transcript_focus;
            mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
            assert_eq!(app.scroll, before - 3);
            mouse(
                &mut app,
                MouseEventKind::ScrollDown,
                popup.content.x,
                popup.content.y,
            );
            assert_eq!(app.scroll, before - 3);
            match kind {
                popup::Kind::Dialog => assert_eq!(app.dialog.as_ref().unwrap().scroll, 5),
                popup::Kind::Settings => {
                    assert_eq!(app.picker.as_ref().unwrap().selected, 1);
                    assert!(!app.picker.as_ref().unwrap().visible);
                    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
                }
                popup::Kind::Slash => assert_eq!(app.slash.selected, 1),
                _ => unreachable!(),
            }
            app.push(Entry::Assistant("弹框打开时的新消息".into()));
            render(&mut app, width, height);
            assert_eq!(app.popups.last().unwrap().area, popup.area);
            assert_eq!(app.transcript_area, area);
            assert_eq!(app.scroll, before - 3);
            assert!(app.unread && !app.follow);
            key(&mut app, KeyCode::Esc);
            render(&mut app, width, height);
            assert!(app.popups.is_empty());
            assert_eq!(app.scroll, before - 3);
            assert_eq!(app.editor.text(), draft);
            assert_eq!(app.editor.cursor(), cursor);
            assert_eq!(app.transcript_focus, focused);
        }
    }
}

#[test]
fn floating_questions_scroll_without_submitting_or_moving_history() {
    let mut app = interactive_app();
    for index in 0..40 {
        app.push(Entry::Assistant(format!("消息 {index}")));
    }
    app.paste("主输入草稿");
    let (send, mut answer) = tokio::sync::oneshot::channel();
    app.request_question(
        interaction::Question::new(app.run.clone().unwrap(), "长问题\n".repeat(80), send)
            .with_options(
                (1..=8)
                    .map(|index| interaction::QuestionOption {
                        label: format!("选项 {index}"),
                        description: "完整说明\n".repeat(20),
                    })
                    .collect(),
            ),
    );
    app.reopen_question();
    app.paste("尚未提交的回答");
    render(&mut app, 80, 18);
    let area = app.transcript_area;
    let popup = *app.popups.last().unwrap();
    let before = app.scroll;
    let option_scroll = app.questions.front().unwrap().scroll;
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, before - 3);
    mouse(
        &mut app,
        MouseEventKind::ScrollDown,
        popup.content.x,
        popup.content.y,
    );
    assert_eq!(app.questions.front().unwrap().scroll, option_scroll + 5);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(answer.try_recv().is_err());
    for _ in 0..30 {
        render(&mut app, 80, 18);
        mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            popup.content.x,
            popup.content.y,
        );
    }
    assert_eq!(app.scroll, before - 3);
    assert_eq!(app.editor.text(), "主输入草稿");
    assert_eq!(
        app.questions.front().unwrap().editor.text(),
        "尚未提交的回答"
    );
    key(&mut app, KeyCode::Esc);
    render(&mut app, 80, 18);
    assert_eq!(app.scroll, before - 3);
    app.reopen_question();
    render(&mut app, 80, 18);
    assert_eq!(app.scroll, before - 3);
    key(&mut app, KeyCode::Enter);
    assert_eq!(answer.try_recv().unwrap(), Some("尚未提交的回答".into()));
}

#[test]
fn floating_approval_and_stop_menu_block_covered_panels_and_stale_coordinates() {
    let mut app = interactive_app();
    for index in 0..40 {
        app.push(Entry::Assistant(format!("消息 {index}")));
    }
    let mut request = permission_request("write");
    request.tool_call.fields.raw_input = Some(serde_json::json!({"text": "详情\n".repeat(80)}));
    let (send, mut receive) = tokio::sync::oneshot::channel();
    app.request_permission(permission::Permission::new(request, send));
    render(&mut app, 120, 40);
    key(&mut app, KeyCode::Tab);
    render(&mut app, 120, 40);
    let approval = *app.popups.last().unwrap();
    let before = app.scroll;
    mouse(
        &mut app,
        MouseEventKind::ScrollDown,
        approval.content.x,
        approval.content.y,
    );
    assert!(app.permissions.front().unwrap().scroll > 0);
    assert_eq!(app.scroll, before);
    mouse(
        &mut app,
        MouseEventKind::ScrollDown,
        approval.content.x,
        approval.content.bottom() + 1,
    );
    assert_eq!(app.permissions.front().unwrap().selected, 2);
    assert!(!app.approval_visible);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(receive.try_recv().is_err());
    ctrl_c(&mut app);
    render(&mut app, 120, 40);
    let stop = *app.popups.last().unwrap();
    assert_eq!(stop.kind, popup::Kind::Stop);
    assert!(!stop
        .area
        .contains((approval.content.x, approval.content.y).into()));
    let detail_scroll = app.permissions.front().unwrap().scroll;
    mouse(
        &mut app,
        MouseEventKind::ScrollUp,
        approval.content.x,
        approval.content.y,
    );
    assert_eq!(app.permissions.front().unwrap().scroll, detail_scroll);
    assert_eq!(app.scroll, before);
    let area = app.transcript_area;
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, before - 3);
    mouse(
        &mut app,
        MouseEventKind::ScrollDown,
        stop.content.x,
        stop.content.y,
    );
    assert_eq!(app.stop_menu.as_ref().unwrap().selected, 1);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    key(&mut app, KeyCode::Esc);
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(
        app.scroll,
        before - 3,
        "closed panel coordinates must not be reused"
    );
    render(&mut app, 20, 6);
    assert!(app.popups.is_empty());
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, before - 3);
    render(&mut app, 120, 40);
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, before - 6);
    assert!(receive.try_recv().is_err());
}

#[test]
fn floating_login_keeps_history_scrollable_and_requires_painted_selection() {
    let mut app = interactive_app();
    app.phase = Phase::Ready;
    app.login_supported = true;
    for index in 0..40 {
        app.push(Entry::Assistant(format!("消息 {index}")));
    }
    app.paste("登录前的草稿");
    let input::Action::Login(request) = app.login_command("") else {
        panic!("login request expected");
    };
    app.login_reply(request.id, Ok(serde_json::json!({"providers": [
        {"id": "openai", "name": "OpenAI", "methods": [{"id": "api_key", "name": "API Key"}]},
        {"id": "anthropic", "name": "Anthropic", "methods": [{"id": "api_key", "name": "API Key"}]}
    ]})));
    render(&mut app, 80, 24);
    let area = app.transcript_area;
    let popup = *app.popups.last().unwrap();
    let before = app.scroll;
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, before - 3);
    mouse(
        &mut app,
        MouseEventKind::ScrollDown,
        popup.content.x,
        popup.content.y,
    );
    assert_eq!(app.scroll, before - 3);
    assert!(!app.login.as_ref().unwrap().visible);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    render(&mut app, 80, 24);
    key(&mut app, KeyCode::Enter);
    assert!(render(&mut app, 80, 24).contains("Anthropic · Sign in"));
    assert_eq!(app.scroll, before - 3);
    assert_eq!(app.editor.text(), "登录前的草稿");
}

#[test]
fn mouse_wheel_scrolls_only_the_history_above_an_approval() {
    let mut app = interactive_app();
    for index in 0..40 {
        app.push(Entry::Assistant(format!("历史消息 {index}")));
    }
    app.paste("审批前的草稿");
    let mut permission = enqueue_permission(&mut app, "write");
    render(&mut app, 80, 24);
    let area = app.transcript_area;
    assert!(!area.is_empty());
    let before = app.scroll;
    let selected = app.permissions.front().unwrap().selected;
    mouse(
        &mut app,
        MouseEventKind::ScrollUp,
        area.x,
        area.bottom() + 3,
    );
    assert_eq!(app.scroll, before);
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, before - 3);
    assert_eq!(app.permissions.front().unwrap().selected, selected);
    assert!(permission.try_recv().is_err());
    assert_eq!(app.editor.text(), "审批前的草稿");
}

#[test]
fn mouse_wheel_ignores_empty_history_and_stale_coordinates_after_resize() {
    let mut app = App::new("test".into());
    render(&mut app, 80, 24);
    let area = app.transcript_area;
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert!(app.follow && app.scroll == 0);
    for index in 0..40 {
        app.push(Entry::Assistant(format!("历史消息 {index}")));
    }
    render(&mut app, 80, 24);
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    let before = app.scroll;
    render(&mut app, 20, 6);
    assert!(app.transcript_area.is_empty());
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert_eq!(app.scroll, before);
    render(&mut app, 40, 12);
    let area = app.transcript_area;
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    assert!(app.scroll < before && !app.follow);
}

#[test]
fn cancellation_and_disconnect_end_pending_cards_and_keep_draft() {
    let mut app = App::new("test".into());
    seed_demo(&mut app);
    app.editor.insert_str("下一步草稿");
    app.finish(Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)));
    assert_eq!(app.phase, Phase::Ready);
    assert_eq!(app.editor.text(), "下一步草稿");
    assert!(!app.entries.iter().any(|e| matches!(e,Entry::Tool(t) if t.status == acp::ToolCallStatus::InProgress || t.status == acp::ToolCallStatus::Pending)));
    app.disconnect("连接断开".into());
    assert_eq!(app.phase, Phase::Disconnected);
    assert!(render(&mut app, 80, 24).contains("Disconnected"));
}

#[test]
fn background_command_keeps_one_live_card_after_the_turn_finishes() {
    let mut app = App::new("test".into());
    app.update(acp::SessionUpdate::ToolCall(
        acp::ToolCall::new("background", "command server").kind(acp::ToolKind::Execute),
    ));
    let progress = |running, output: &str| {
        acp::SessionUpdate::ToolCallUpdate(
            acp::ToolCallUpdate::new(
                "background",
                acp::ToolCallUpdateFields::new()
                    .status(if running {
                        acp::ToolCallStatus::InProgress
                    } else {
                        acp::ToolCallStatus::Completed
                    })
                    .raw_output(serde_json::json!({"output": output})),
            )
            .meta(
                serde_json::json!({"mindcode": {"processRunning": running}})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
    };
    app.update(progress(true, "server ready"));
    app.finish(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)));
    app.update(progress(true, "server ready\nrequest handled"));
    let Entry::Tool(tool) = &app.entries[0] else {
        panic!()
    };
    assert_eq!(tool.status, acp::ToolCallStatus::InProgress);
    assert_eq!(tool.output, "server ready\nrequest handled");
    app.update(progress(false, "server stopped"));
    assert_eq!(
        app.entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Tool(_)))
            .count(),
        1
    );
    let Entry::Tool(tool) = &app.entries[0] else {
        panic!()
    };
    assert_eq!(tool.status, acp::ToolCallStatus::Completed);
    assert!(!tool.process_running);
}

#[test]
fn unicode_wrap_and_tool_output_are_bounded_and_terminal_safe() {
    assert_eq!(view::wrap("中文🦀e\u{301}", 4), vec!["中文", "🦀e\u{301}"]);
    assert!(!state::clean("\x1b[31mtext\x07").contains('\x1b'));
    assert!(!state::clean("\x1b[31mtext\x07").contains('\x07'));
    assert!(state::limited(&"文".repeat(20000)).ends_with("output truncated"));
}

#[test]
fn markdown_renders_headings_highlighted_code_and_tables() {
    use ratatui::style::Modifier;
    let source = "## 说明\n**重点** 与 `inline`\n\n```rust\nlet count = 4;\n```\n\n| 工具 | 状态 |\n|---|---|\n| read | 完成 |";
    let lines = crate::presentation::text::markdown(source, 64);
    let text = lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("说明") && text.contains("let count = 4;"),
        "{text}"
    );
    assert!(text.contains("工具") && text.contains("read"), "{text}");
    assert!(
        !text.contains("##") && !text.contains("**") && !text.contains("```"),
        "{text}"
    );
    assert!(lines
        .iter()
        .flat_map(|l| &l.spans)
        .any(|s| s.content.contains("重点") && s.style.add_modifier.contains(Modifier::BOLD)));
    let theme = crate::presentation::theme::Theme::current();
    assert!(lines
        .iter()
        .any(|line| line.style.bg == Some(theme.md_code_bg)));
    assert!(lines.iter().all(|l| l.width() <= 64));
}

#[test]
fn streamed_markdown_matches_complete_rendering_after_updates_and_resize() {
    let mut streamed = App::new("test".into());
    streamed.push(Entry::Assistant(
        "历史回答\n\n```rust\nlet old = 1;\n```".into(),
    ));
    streamed.begin("继续".into());
    render(&mut streamed, 80, 24);
    streamed.follow = false;
    let chunks = [
        "## 新回答\n\n**中",
        "文🦀**\n\n```ru",
        "st\nlet value = 2;\n",
        "```\n\n尾段",
    ];
    for chunk in chunks {
        streamed.update(acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(chunk.into()),
        ));
        render(&mut streamed, 80, 24);
        assert!(streamed.busy());
        assert_eq!(streamed.scroll, 0);
    }
    assert!(streamed.unread);
    let mut complete = App::new("test".into());
    complete.push(Entry::Assistant(
        "历史回答\n\n```rust\nlet old = 1;\n```".into(),
    ));
    complete.begin("继续".into());
    complete.push(Entry::Assistant(chunks.concat()));
    for (width, height) in [(80, 24), (40, 12), (120, 40)] {
        render(&mut streamed, width, height);
        render(&mut complete, width, height);
        assert_eq!(streamed.rendered, complete.rendered);
    }
    streamed.finish(Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)));
    streamed.begin("下一轮".into());
    assert!(streamed.entries.iter().any(
        |entry| matches!(entry, Entry::Notice(text) if text.contains("output is incomplete"))
    ));
}

#[test]
fn editor_wraps_unicode_and_preserves_cursor_and_undo() {
    let mut app = App::new("/workspace".into());
    app.model = "test-model".into();
    app.phase = Phase::Ready;
    let input = format!("{}e\u{301}", "中文 🦀 ".repeat(25));
    app.editor.insert_str(&input);
    let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
    terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
    assert!(app.editor.desired_height(32) > 3);
    let cursor = terminal.get_cursor_position().unwrap();
    let layout = crate::presentation::chrome::AgentViewLayout::compute(
        ratatui::layout::Rect::new(0, 0, 40, 12),
        app.editor.desired_height(32),
    );
    assert!(layout.prompt.contains(cursor));
    assert!(cursor.y > layout.prompt.y && cursor.y < layout.prompt.bottom() - 1);
    assert!(cursor.x < layout.prompt.right() - 1);
    app.editor.input(crossterm::event::KeyEvent::new(
        KeyCode::Backspace,
        KeyModifiers::NONE,
    ));
    assert_eq!(app.editor.text(), input.strip_suffix("e\u{301}").unwrap());
    assert!(app.editor.undo());
    assert_eq!(app.editor.text(), input);
    for (width, height) in [(24, 8), (40, 12), (120, 40)] {
        render(&mut app, width, height);
    }
    assert_eq!(app.editor.text(), input);
}

#[test]
fn transcript_rows_keep_equal_side_padding_and_aligned_wrapping() {
    for (width, height) in [(80, 28), (40, 24), (24, 16)] {
        let mut app = interactive_app();
        app.entries.clear();
        app.push(Entry::User(
            "用户消息：请检查修改，并保留已有的配置。".into(),
        ));
        app.push(Entry::Assistant(
            "回复内容：正在检查长行换行、中文和 Unicode 🦀，并确认所有消息从同一位置开始。".into(),
        ));
        app.update(acp::SessionUpdate::ToolCall(
            acp::ToolCall::new("read", "read src/main.rs")
                .kind(acp::ToolKind::Read)
                .status(acp::ToolCallStatus::Completed),
        ));
        app.enqueue("待发送消息：验证完成后再继续下一步。".into());
        app.promote = None;
        app.hint = "Working…".into();
        snapshot(
            &mut app,
            &format!("transcript_alignment_{width}x{height}"),
            width,
            height,
        );
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let area = app.transcript_area;
        let prefix = selection::PREFIX as usize;
        for (line, meta) in app.rendered.iter().zip(&app.rendered_meta) {
            assert!(
                line.width() <= area.width as usize - prefix,
                "row reaches the right padding: {line:?}"
            );
            if meta.text {
                let text = line.to_string();
                assert_eq!(
                    text.chars().take(prefix).collect::<String>().width(),
                    prefix
                );
                if meta.continued {
                    assert!(text.starts_with("    "), "{text}");
                }
            }
        }
        for start in ["用户", "回复", "Read", "待发送"] {
            let line = app
                .rendered
                .iter()
                .find(|line| line.to_string().contains(start))
                .unwrap();
            let text = line.to_string();
            assert_eq!(text[..text.find(start).unwrap()].width(), prefix);
        }
        for y in area.y..area.bottom() {
            for x in area.right() - selection::PREFIX..area.right() - 1 {
                assert_eq!(terminal.backend().buffer()[(x, y)].symbol(), " ");
            }
        }
        assert!(app
            .rendered_meta
            .iter()
            .any(|meta| meta.text && meta.entry == app.entries.len()));
    }
}

#[test]
fn edit_diffs_keep_status_truth_and_survive_partial_acp_updates() {
    let mut app = App::new("test".into());
    app.update(acp::SessionUpdate::ToolCall(acp::ToolCall::new("edit", "edit src/main.rs")
        .kind(acp::ToolKind::Edit)
        .raw_input(serde_json::json!({"path":"src/main.rs","old_text":"let n = 1;\n","new_text":"let n = 4;\n"}))));
    app.expand(Some(true));
    let pending = render(&mut app, 100, 32);
    assert!(
        pending.contains("Proposed") && pending.contains("relative lines"),
        "{pending}"
    );
    assert!(
        pending.contains("- let n = 1;") && pending.contains("+ let n = 4;"),
        "{pending}"
    );
    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "edit",
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::Completed),
        ),
    ));
    let completed = render(&mut app, 100, 32);
    assert!(
        completed.contains("relative lines") && !completed.contains("Proposed"),
        "{completed}"
    );
    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "edit",
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::Failed),
        ),
    ));
    assert!(render(&mut app, 100, 32).contains("Unconfirmed"));
    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "edit",
            acp::ToolCallUpdateFields::new().content(vec![acp::ToolCallContent::Diff(
                acp::Diff::new("src/main.rs", "new\n").old_text("old\n"),
            )]),
        ),
    ));
    let diff = render(&mut app, 100, 32);
    assert!(
        !diff.contains("relative lines") && diff.contains("+ new"),
        "{diff}"
    );
    assert!(
        !diff.contains("let n"),
        "ACP diff takes precedence over request snippets"
    );
    let Entry::Tool(tool) = &app.entries[0] else {
        panic!()
    };
    assert!(tool.expanded);
    assert_eq!(tool.status, acp::ToolCallStatus::Failed);
}

#[test]
fn tools_that_never_ran_are_shown_as_skipped_not_failed() {
    let mut app = App::new("test".into());
    let skipped = serde_json::json!({"mindcode": {"skipped": true}})
        .as_object()
        .unwrap()
        .clone();
    app.update(acp::SessionUpdate::ToolCall(acp::ToolCall::new(
        "live",
        "command cargo test",
    )));
    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "live",
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::Failed),
        )
        .meta(skipped.clone()),
    ));
    // A restored conversation carries the mark on the call itself.
    app.update(acp::SessionUpdate::ToolCall(
        acp::ToolCall::new("restored", "read notes.md")
            .status(acp::ToolCallStatus::Failed)
            .meta(skipped),
    ));
    app.update(acp::SessionUpdate::ToolCall(
        acp::ToolCall::new("broken", "read gone.md").status(acp::ToolCallStatus::Failed),
    ));
    let screen = render(&mut app, 80, 24);
    assert!(screen.contains("Run cargo test  Skipped"), "{screen}");
    assert!(screen.contains("Read notes.md  Skipped"), "{screen}");
    assert!(screen.contains("Read gone.md  Failed"), "{screen}");
}

#[test]
fn edit_previews_show_counts_line_numbers_and_keep_color_inside_the_body() {
    let old =
        "fn retry() {\n    let limit = 1;\n    println!(\"请求失败后会重试，保留已有设置\");\n}\n";
    let new = "fn retry() {\n    let limit = 3;\n    let delay_ms = 500;\n    println!(\"请求失败后会重试，保留已有设置\");\n}\n";
    for full_file in [true, false] {
        for (width, height) in [(80, 28), (40, 24)] {
            let mut app = interactive_app();
            let mut call = acp::ToolCall::new("edit", "edit src/retry.rs")
                .kind(acp::ToolKind::Edit)
                .status(if full_file {
                    acp::ToolCallStatus::Completed
                } else {
                    acp::ToolCallStatus::Pending
                })
                .raw_input(serde_json::json!({
                    "path":"src/retry.rs", "old_text":old, "new_text":new,
                }));
            if full_file {
                call = call.content(vec![acp::ToolCallContent::Diff(
                    acp::Diff::new("src/retry.rs", new).old_text(old),
                )]);
            }
            app.update(acp::SessionUpdate::ToolCall(call));
            app.selected = app.entries.len() - 1;
            app.expand(Some(true));
            let kind = if full_file { "file" } else { "snippet" };
            snapshot(
                &mut app,
                &format!("edit_{kind}_{width}x{height}"),
                width,
                height,
            );
            let mut rows = String::new();
            for (line, meta) in app.rendered.iter().zip(&app.rendered_meta) {
                if !meta.continued {
                    rows.push('\n');
                }
                rows.extend(line.to_string().chars().skip(selection::PREFIX as usize));
            }
            assert!(rows.contains("+2 −1"), "{rows}");
            assert_eq!(rows.contains("relative lines"), !full_file);
            assert_eq!(rows.contains("Proposed"), !full_file);
            assert!(!rows.contains("Input ·") && !rows.contains("File diff"));
            if width == 80 {
                assert_eq!(rows.matches("src/retry.rs").count(), 1, "{rows}");
            }
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
            let area = app.transcript_area;
            let theme = crate::presentation::theme::Theme::current();
            for color in [theme.diff_insert_bg, theme.diff_delete_bg] {
                let (row, _) = app
                    .rendered
                    .iter()
                    .enumerate()
                    .skip(app.scroll)
                    .take(app.viewport_height)
                    .find(|(_, line)| line.style.bg == Some(color))
                    .unwrap();
                let y = area.y + (row - app.scroll) as u16;
                let buffer = terminal.backend().buffer();
                assert_eq!(buffer[(area.x + selection::PREFIX, y)].bg, color);
                assert_eq!(buffer[(area.right() - selection::PREFIX - 1, y)].bg, color);
                assert_eq!(buffer[(area.x, y)].bg, theme.bg_base);
                assert_eq!(
                    buffer[(area.right() - selection::PREFIX, y)].bg,
                    theme.bg_base
                );
            }
        }
    }
}

#[test]
fn read_and_command_results_unwrap_payloads_and_keep_error_output() {
    let mut app = App::new("test".into());
    app.update(acp::SessionUpdate::ToolCall(acp::ToolCall::new("read", "read file.rs")
        .raw_output(serde_json::json!({"status":"success","data":{"content":"fn main() {}","path":"file.rs"}}))));
    app.expand(Some(true));
    app.update(acp::SessionUpdate::ToolCall(acp::ToolCall::new("run", "command test")
        .status(acp::ToolCallStatus::Failed)
        .raw_output(serde_json::json!({"status":"failure","data":{"stdout":"normal","stderr":"problem","exit_code":1,"truncated":true}}))));
    app.selected = 1;
    app.expand(Some(true));
    let screen = render(&mut app, 100, 32);
    assert!(
        screen.contains("fn main() {}") && !screen.contains("\"data\""),
        "{screen}"
    );
    assert!(screen.contains("normal") && screen.contains("stderr:") && screen.contains("problem"));
    assert!(screen.contains("exit: 1") && screen.contains("output truncated"));
}

#[test]
fn conversation_layout_snapshots() {
    for (width, height, expanded) in [(80, 24, false), (120, 40, true), (40, 12, false)] {
        let mut app = App::new("/workspace/mindcode".into());
        seed_demo(&mut app);
        app.started = None;
        app.editor
            .insert_str("继续检查工具并发与取消流程。\n保留中文草稿 🦀");
        if expanded {
            app.selected = app.entries.len() - 1;
            app.expand(Some(true));
        }
        snapshot(
            &mut app,
            &format!("conversation_{width}x{height}"),
            width,
            height,
        );
    }
}

#[test]
fn interaction_layout_snapshots() {
    for (mode, width, height) in [
        ("approval", 80, 24),
        ("approval", 40, 12),
        ("approval", 32, 10),
        ("approval_expanded", 120, 40),
        ("slash", 80, 24),
        ("slash", 40, 12),
        ("help", 80, 24),
    ] {
        let mut app = App::new("/workspace/mindcode".into());
        seed_demo(&mut app);
        app.started = None;
        let (send, _receive) = tokio::sync::oneshot::channel();
        match mode {
            "slash" => app.paste("/"),
            "help" => {
                app.paste("/help");
                key(&mut app, KeyCode::Enter);
            }
            "approval_expanded" => {
                let old = (0..24)
                    .map(|i| format!("let value_{i} = 1;\n"))
                    .collect::<String>();
                let new = old.replace("= 1", "= 4");
                let mut request = permission_request("edit");
                request.tool_call.fields.title = Some("编辑 src/example.rs".into());
                request.tool_call.fields.content = Some(vec![acp::ToolCallContent::Diff(
                    acp::Diff::new("src/example.rs", new).old_text(old),
                )]);
                let mut permission = permission::Permission::new(request, send);
                permission.expanded = true;
                app.request_permission(permission);
            }
            _ => {
                app.permissions.push_back(permission::Permission::demo());
            }
        }
        if mode.starts_with("approval") {
            app.editor.insert_str("审批后继续，保留这份草稿。");
        }
        snapshot(&mut app, &format!("{mode}_{width}x{height}"), width, height);
    }
}

#[test]
fn startup_layout_snapshots() {
    for (width, height) in [(80, 24), (120, 40), (40, 12), (24, 8)] {
        let mut app = App::new("/workspace/mindcode".into());
        app.new_session("session".into(), "fixture-model".into());
        snapshot(
            &mut app,
            &format!("startup_{width}x{height}"),
            width,
            height,
        );
    }
}

#[test]
fn command_cards_anchor_above_the_prompt_and_leave_history_and_drafts_in_place() {
    use crate::presentation::chrome::AgentViewLayout;
    use ratatui::layout::Rect;
    for (width, height) in [(120, 40), (80, 24), (60, 18)] {
        for command in ["model", "permissions", "heartbeat", "login"] {
            let mut app = App::new("/workspace/mindcode".into());
            app.new_session("session".into(), "fixture-model".into());
            for index in 0..60 {
                app.push(Entry::Assistant(format!("History message {index}")));
            }
            app.editor.set_text("保留主输入草稿");
            render(&mut app, width, height);
            let before = (app.transcript_area, app.viewport_height);
            if command == "login" {
                app.login_supported = true;
                let input::Action::Login(request) = app.login_command("") else {
                    panic!("login request");
                };
                app.login_reply(request.id, Ok(serde_json::json!({"providers":[{"id":"openai","name":"OpenAI","methods":[{"id":"api_key","name":"API Key"}]}]})));
            } else {
                let mut options = settings_options("first", "ask_user");
                options.push(acp::SessionConfigOption::select(
                    "heartbeat",
                    "Heartbeat",
                    "off",
                    vec![
                        acp::SessionConfigSelectOption::new("off", "Off"),
                        acp::SessionConfigSelectOption::new("on", "On"),
                    ],
                ));
                app.apply_settings(options);
                app.settings_command(command, "");
            }
            let screen = render(&mut app, width, height);
            let prompt = AgentViewLayout::compute(Rect::new(0, 0, width, height), 1).prompt;
            let popup = *app.popups.last().unwrap();
            assert_eq!(popup.area.x, prompt.x);
            assert_eq!(popup.area.bottom() + 1, prompt.y);
            assert!(popup.area.width < prompt.width);
            assert!(screen.contains("保留主输入草稿"));
            assert_eq!((app.transcript_area, app.viewport_height), before);
            let scroll = app.scroll;
            mouse(&mut app, MouseEventKind::ScrollUp, before.0.x, before.0.y);
            assert_eq!(app.scroll, scroll - 3);
            render(&mut app, width, height);
            assert_eq!(app.popups.last().unwrap().area, popup.area);
            key(&mut app, KeyCode::Esc);
            assert_eq!(app.editor.text(), "保留主输入草稿");
        }
    }
}

#[test]
fn concise_command_card_snapshots() {
    for (width, height) in [(120, 32), (80, 24), (40, 12), (24, 8)] {
        let mut app = App::new("/workspace/mindcode".into());
        app.new_session("session".into(), "fixture-model".into());
        app.editor.set_text("保留主输入草稿");
        app.apply_settings(settings_options("first", "ask_user"));
        app.settings_command("permissions", "");
        snapshot(
            &mut app,
            &format!("permissions_{width}x{height}"),
            width,
            height,
        );
        app.apply_settings(vec![acp::SessionConfigOption::select(
            "heartbeat",
            "Heartbeat",
            "off",
            vec![
                acp::SessionConfigSelectOption::new("off", "Off"),
                acp::SessionConfigSelectOption::new("on", "On"),
            ],
        )]);
        app.settings_command("heartbeat", "");
        snapshot(
            &mut app,
            &format!("heartbeat_{width}x{height}"),
            width,
            height,
        );
    }
}

#[test]
fn login_provider_layout_snapshots() {
    for (width, height) in [(80, 24), (40, 12), (24, 8)] {
        let mut app = App::new("/workspace/mindcode".into());
        app.awaiting_login();
        app.login_supported = true;
        let input::Action::Login(request) = app.login_command("") else {
            panic!("login request expected");
        };
        app.login_reply(
            request.id,
            Ok(serde_json::json!({"providers":[{
                "id":"openai", "name":"OpenAI", "methods":[
                    {"id":"api_key","name":"API Key"},
                    {"id":"oauth","name":"OAuth (ChatGPT)"}
                ]
            }]})),
        );
        snapshot(&mut app, &format!("login_{width}x{height}"), width, height);
    }
}

#[test]
fn login_flow_keeps_actions_visible_in_compact_panels() {
    for (width, height) in [(80, 24), (40, 12)] {
        let mut app = App::new("/workspace/mindcode".into());
        app.awaiting_login();
        app.login_supported = true;
        let input::Action::Login(request) = app.login_command("") else {
            panic!("login request expected");
        };
        app.login_reply(
            request.id,
            Ok(serde_json::json!({"providers":[{
                "id":"openai", "name":"OpenAI", "methods":[
                    {"id":"api_key","name":"API Key"},
                    {"id":"oauth","name":"OAuth (ChatGPT / Codex)"}
                ]
            }]})),
        );
        render(&mut app, width, height);
        key(&mut app, KeyCode::Enter);
        snapshot(
            &mut app,
            &format!("login_methods_{width}x{height}"),
            width,
            height,
        );
        key(&mut app, KeyCode::Down);
        render(&mut app, width, height);
        let input::Action::Login(start) = key(&mut app, KeyCode::Enter) else {
            panic!("OAuth start expected");
        };
        let input::Action::Login(wait) = app.login_reply(
            start.id,
            Ok(serde_json::json!({"attemptId":"fixture","url":"https://auth.example/authorize"})),
        ) else {
            panic!("OAuth wait expected");
        };
        snapshot(
            &mut app,
            &format!("login_waiting_{width}x{height}"),
            width,
            height,
        );
        let input::Action::Login(models) = app.login_reply(wait.id, Ok(serde_json::json!({})))
        else {
            panic!("model catalog expected");
        };
        app.login_reply(models.id, Err("Unable to load models. Check your connection and retry; your login has been saved.".into()));
        snapshot(
            &mut app,
            &format!("login_error_{width}x{height}"),
            width,
            height,
        );
        let input::Action::Login(retry) = key(&mut app, KeyCode::Enter) else {
            panic!("model catalog retry expected");
        };
        app.login_reply(
            retry.id,
            Ok(serde_json::json!({"models":[
                {"id":"model-fast","name":"Fast model"},
                {"id":"model-reasoning","name":"Reasoning model"}
            ]})),
        );
        app.paste("reasoning");
        snapshot(
            &mut app,
            &format!("login_models_{width}x{height}"),
            width,
            height,
        );
    }
}

#[test]
fn settings_panels_keep_search_and_actions_visible() {
    for (width, height) in [(80, 24), (40, 12), (24, 8)] {
        let mut app = App::new("/workspace/mindcode".into());
        app.new_session("session".into(), "first".into());
        app.apply_settings(settings_options("first", "ask_user"));
        app.settings_command("model", "");
        snapshot(&mut app, &format!("model_{width}x{height}"), width, height);
    }
}

#[test]
fn compaction_spinner_and_clock_use_the_compaction_start_instead_of_the_turn_start() {
    use std::time::{Duration, Instant};
    for phase in [Phase::Ready, Phase::Running] {
        let mut app = App::new("/workspace".into());
        app.new_session("session".into(), "fixture-model".into());
        app.phase = phase;
        app.started = Some(Instant::now() - Duration::from_secs(120));
        app.compaction_status(
            crate::compaction::Status::parse(&serde_json::json!({
                "id":"compact", "trigger":"automatic", "state":"started",
                "beforeTokens":184320, "estimated":true
            }))
            .unwrap(),
        );
        assert!(app.compaction_started.is_some());
        app.compaction_started = Some(Instant::now() + Duration::from_secs(1));
        let first = render(&mut app, 80, 24);
        let first = first
            .lines()
            .find(|line| line.contains("Compacting"))
            .unwrap();
        assert!(first.contains('⠋') && first.contains("0s"));
        app.compaction_started = Some(Instant::now() - Duration::from_millis(2500));
        let later = render(&mut app, 80, 24);
        let later = later
            .lines()
            .find(|line| line.contains("Compacting"))
            .unwrap();
        assert!(!later.contains('⠋') && later.contains("2s"), "{later}");
        assert!(app.entries.is_empty());
    }
}

#[test]
fn compaction_progress_and_results_keep_the_prompt_and_history_in_place() {
    for (width, height) in [(120, 32), (80, 24), (40, 12), (24, 8)] {
        let mut app = App::new("/workspace/mindcode".into());
        app.new_session("session".into(), "fixture-model".into());
        app.push(Entry::User("整理当前任务的上下文".into()));
        app.push(Entry::Assistant(
            "已完成接口检查，接下来验证错误处理。".into(),
        ));
        app.editor.set_text("保留草稿");
        render(&mut app, width, height);
        let area = app.transcript_area;
        let count = app.entries.len();
        let status = |state: &str| {
            crate::compaction::Status::parse(&serde_json::json!({
                "id":"compact-1", "trigger":"automatic", "state":state,
                "beforeTokens":184320, "afterTokens":43008, "estimated":true,
                "elapsedMs":8200, "reason":"Provider unavailable; retry later"
            }))
            .unwrap()
        };
        app.compaction_status(status("started"));
        assert!(app.compaction_started.is_some());
        // Freeze this capture at the first animation frame.
        app.compaction_started = None;
        let screen = render(&mut app, width, height);
        assert!(screen.contains('⠋') && screen.contains("Compacting"));
        assert!(screen.contains("保留草稿"));
        assert_eq!(app.entries.len(), count);
        assert_eq!(app.transcript_area, area);
        assert!(app.popups.is_empty());
        snapshot(
            &mut app,
            &format!("compacting_{width}x{height}"),
            width,
            height,
        );
        app.compaction_status(status("finished"));
        let screen = render(&mut app, width, height);
        assert!(!screen.contains('⠋'));
        assert!(screen.contains("8.2s") && screen.contains("保留草稿"));
        let mut visible_history = screen;
        while app.scroll > 0 {
            app.page(false);
            visible_history.push_str(&render(&mut app, width, height));
        }
        assert!(
            visible_history.contains("~180K") && visible_history.contains("42K"),
            "{width}x{height}: {:?}",
            app.rendered
        );
        app.follow = true;
        assert_eq!(app.entries.len(), count + 1);
        assert_eq!(app.transcript_area, area);
        snapshot(
            &mut app,
            &format!("compacted_{width}x{height}"),
            width,
            height,
        );
        let mut failed = status("failed");
        failed.id = "compact-2".into();
        app.compaction_status(failed);
        snapshot(
            &mut app,
            &format!("compaction_failed_{width}x{height}"),
            width,
            height,
        );
    }
}

fn snapshot(app: &mut App, name: &str, width: u16, height: u16) {
    use std::{fs, path::Path};
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| view::draw(frame, app)).unwrap();
    let buffer = terminal.backend().buffer();
    let actual = format!("{}\n", screen_text(buffer, width));
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/snapshots")
        .join(format!("{name}.txt"));
    if std::env::var_os("UPDATE_TUI_SNAPSHOTS").is_some() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &actual).unwrap();
    } else {
        assert_eq!(
            actual,
            fs::read_to_string(&path).unwrap(),
            "snapshot {name}"
        );
    }
    // Optional cell capture for rendering the same snapshots as reviewable images.
    if let Some(directory) = std::env::var_os("TUI_CAPTURE_DIR") {
        let cells: Vec<_> = buffer.content().iter().map(|cell| serde_json::json!({
                "text":cell.symbol(), "fg":format!("{:?}",cell.fg), "bg":format!("{:?}",cell.bg),
                "width":cell.symbol().width().max(1),
            "bold":cell.modifier.contains(ratatui::style::Modifier::BOLD),
        })).collect();
        let path = Path::new(&directory);
        fs::create_dir_all(path).unwrap();
        fs::write(
            path.join(format!("{name}.json")),
            serde_json::to_vec(&serde_json::json!({"width":width,"height":height,"cells":cells}))
                .unwrap(),
        )
        .unwrap();
    }
}

fn interactive_app() -> App {
    let mut app = App::new("/workspace/mindcode".into());
    app.new_session("session".into(), "fixture-model".into());
    app.interactions = true;
    app.begin("请检查项目".into());
    app.set_run(Some(interaction::RunIdentity {
        task_id: "task".into(),
        run_number: 1,
    }));
    app.started = None;
    app
}

fn enqueue_question(app: &mut App, text: &str) -> tokio::sync::oneshot::Receiver<Option<String>> {
    let (send, receive) = tokio::sync::oneshot::channel();
    app.request_question(interaction::Question::new(
        app.run.clone().unwrap(),
        text.into(),
        send,
    ));
    app.reopen_question();
    receive
}

#[test]
fn questions_use_independent_multiline_input_and_fresh_enter_preserving_draft() {
    let mut app = interactive_app();
    app.paste("原来的草稿 🦀");
    let mut answer = enqueue_question(&mut app, "请确认验证范围？");
    app.paste("检查中文\r\nUnicode 🦀");
    key(&mut app, KeyCode::Enter);
    assert!(
        answer.try_recv().is_err(),
        "question must be painted before sending"
    );
    let screen = render(&mut app, 80, 24);
    assert!(screen.contains("请确认验证范围"), "{screen}");
    assert!(!screen.contains("draft kept"), "{screen}");
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        app.key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            kind,
        ));
        assert!(answer.try_recv().is_err());
    }
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(answer.try_recv().is_err());
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    app.paste("以及取消收尾");
    assert_eq!(app.editor.text(), "原来的草稿 🦀");
    render(&mut app, 80, 24);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(
        answer.try_recv().unwrap(),
        Some("检查中文\nUnicode 🦀\n以及取消收尾".into())
    );
    assert_eq!(app.phase, Phase::Running);
    assert!(app.questions.is_empty());
    assert_eq!(
        app.entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Assistant(text) if text == "请确认验证范围？"))
            .count(),
        1
    );
    assert_eq!(
        app.entries
            .iter()
            .filter(|entry| matches!(entry, Entry::User(text) if text.starts_with("检查中文")))
            .count(),
        1
    );
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.editor.text(), "原来的草稿 🦀");
}

#[test]
fn question_limits_cancellation_and_expiry_do_not_submit_or_lose_main_draft() {
    let mut app = interactive_app();
    app.paste("保留");
    let mut answer = enqueue_question(&mut app, "范围？");
    render(&mut app, 80, 24);
    key(&mut app, KeyCode::Enter);
    assert!(answer.try_recv().is_err());
    app.paste(&"x".repeat(64 * 1024 + 1));
    assert!(app.questions.front().unwrap().editor.text().is_empty());
    app.questions
        .front_mut()
        .unwrap()
        .editor
        .set_text(&"x".repeat(64 * 1024 + 1));
    key(&mut app, KeyCode::Enter);
    assert!(answer.try_recv().is_err());
    assert!(app.hint.contains("64 KiB"));
    assert_eq!(key(&mut app, KeyCode::Esc), input::Action::None);
    assert!(answer.try_recv().is_err());
    assert_eq!(app.phase, Phase::Running);
    assert_eq!(app.editor.text(), "保留");
    app.finish(Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)));
    assert_eq!(answer.try_recv().unwrap(), None);
    assert_eq!(ctrl_c(&mut app), input::Action::None);
    assert_eq!(app.editor.text(), "保留");

    for finish in 0..4 {
        let mut app = interactive_app();
        app.paste("保留");
        let mut answer = enqueue_question(&mut app, "范围？");
        match finish {
            0 => app.set_run(None),
            1 => app.finish(Ok(acp::PromptResponse::new(acp::StopReason::Cancelled))),
            2 => app.disconnect("closed".into()),
            _ => app.new_session("next".into(), "model".into()),
        }
        assert_eq!(answer.try_recv().unwrap(), None);
        assert_eq!(app.editor.text(), "保留");
    }
    let mut app = interactive_app();
    let expired = enqueue_question(&mut app, "已过期");
    drop(expired);
    render(&mut app, 80, 24);
    assert!(app.questions.is_empty());
}

#[test]
fn question_arrivals_keep_drafts_and_do_not_replace_the_open_question() {
    let mut app = interactive_app();
    app.paste("主输入草稿");
    let (send, mut first) = tokio::sync::oneshot::channel();
    app.request_question(interaction::Question::new(
        app.run.clone().unwrap(),
        "第一个问题？".into(),
        send,
    ));
    assert!(!app.question_open());
    assert_eq!(app.editor.text(), "主输入草稿");
    let screen = render(&mut app, 80, 24);
    assert!(screen.contains("/answer"), "{screen}");
    let pending = app.question_pending_area;
    assert!(!pending.is_empty());
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        pending.x,
        pending.y,
    );
    assert!(app.question_open());
    app.paste("回答草稿");
    let (send, mut second) = tokio::sync::oneshot::channel();
    app.request_question(interaction::Question::new(
        app.run.clone().unwrap(),
        "第二个问题？".into(),
        send,
    ));
    assert_eq!(app.questions.front().unwrap().text, "第一个问题？");
    assert_eq!(app.questions.front().unwrap().editor.text(), "回答草稿");
    assert!(!app
        .entries
        .iter()
        .any(|entry| matches!(entry, Entry::Assistant(text) if text == "第二个问题？")));
    key(&mut app, KeyCode::Esc);
    assert!(!app.question_open());
    assert!(first.try_recv().is_err());
    app.reopen_question();
    key(&mut app, KeyCode::Enter);
    assert!(first.try_recv().is_err(), "reopened card must be painted");
    render(&mut app, 80, 24);
    key(&mut app, KeyCode::Enter);
    assert_eq!(first.try_recv().unwrap(), Some("回答草稿".into()));
    assert!(app.question_open());
    assert_eq!(app.questions.front().unwrap().text, "第二个问题？");
    assert!(
        matches!(&app.entries[1..], [Entry::Assistant(first), Entry::User(answer), Entry::Assistant(second)] if first == "第一个问题？" && answer == "回答草稿" && second == "第二个问题？")
    );
    key(&mut app, KeyCode::Enter);
    assert!(
        second.try_recv().is_err(),
        "the next card is not painted yet"
    );
    assert_eq!(app.editor.text(), "主输入草稿");
}

#[test]
fn question_choices_keep_context_visible_and_accept_freeform_answers() {
    for (width, height) in [(120, 32), (80, 24), (40, 12)] {
        let mut app = interactive_app();
        app.push(Entry::Assistant("修改已完成，接下来验证。".into()));
        let (send, mut answer) = tokio::sync::oneshot::channel();
        app.request_question(
            interaction::Question::new(app.run.clone().unwrap(), "需要验证哪些内容？".into(), send)
                .with_options(vec![
                    interaction::QuestionOption {
                        label: "当前组件".into(),
                        description: "先检查这次修改".into(),
                    },
                    interaction::QuestionOption {
                        label: "整个工作区".into(),
                        description: String::new(),
                    },
                ]),
        );
        app.reopen_question();
        snapshot(
            &mut app,
            &format!("question_choices_{width}x{height}"),
            width,
            height,
        );
        let screen = render(&mut app, width, height);
        if width == 80 {
            assert!(screen.contains("修改已完成"), "{screen}");
        }
        assert!(!screen.contains("draft kept"), "{screen}");
        app.paste("只检查文档");
        render(&mut app, width, height);
        key(&mut app, KeyCode::Enter);
        assert_eq!(answer.try_recv().unwrap(), Some("只检查文档".into()));
        assert_eq!(
            app.entries
                .iter()
                .filter(|entry| matches!(entry,
                Entry::Assistant(text) if text.contains("需要验证哪些内容？")))
                .count(),
            1
        );
    }
}

#[test]
fn running_input_queues_then_a_second_fresh_enter_requests_delivery() {
    let mut app = interactive_app();
    app.paste("先验证取消收尾");
    let input::Action::Enqueue { id, text } = key(&mut app, KeyCode::Enter) else {
        panic!("enqueue");
    };
    assert_eq!(text, "先验证取消收尾");
    assert!(app.editor.text().is_empty());
    assert_eq!(app.queued.len(), 1);
    assert_eq!(app.entries.len(), 1);
    assert!(render(&mut app, 80, 24).contains("Queued"));
    let transcript: Vec<_> = app.rendered.iter().map(ToString::to_string).collect();
    assert!(!transcript.iter().any(|line| line.contains("Queued")));
    let row = transcript
        .iter()
        .position(|line| line.contains("先验证取消收尾"))
        .unwrap();
    assert_eq!(transcript[row].trim(), "› 先验证取消收尾");
    assert!(transcript[row - 1].trim().is_empty() && transcript[row + 1].trim().is_empty());
    assert!(!slash::catalog(false, &[], true, app.command_support())
        .iter()
        .any(|item| item.name == "steer"));
    app.interactions = false;
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.queued.len(), 1);
    app.interactions = true;
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        assert_eq!(
            app.key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                kind
            )),
            input::Action::None
        );
    }
    app.update(acp::SessionUpdate::AgentMessageChunk(
        acp::ContentChunk::new("当前回复".into()),
    ));
    app.update(acp::SessionUpdate::AgentMessageChunk(
        acp::ContentChunk::new("继续输出".into()),
    ));
    assert!(
        matches!(app.entries.last(), Some(Entry::Assistant(text)) if text == "当前回复继续输出")
    );
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::SendNow(id.clone())
    );
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    app.steered(id.clone(), Err("stale run".into()));
    assert_eq!(app.queued.len(), 1);
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::SendNow(id.clone())
    );
    app.paste("下一条草稿");
    app.steered(id.clone(), Ok(()));
    assert_eq!(app.editor.text(), "下一条草稿");
    assert_eq!(app.queued.len(), 1, "acknowledgement is not delivery");
    assert!(render(&mut app, 80, 24).contains("Accepted"));
    assert!(!app
        .rendered
        .iter()
        .any(|line| line.to_string().contains("Accepted")));
    let chunk = acp::ContentChunk::new("先验证取消收尾".into()).meta(
        serde_json::json!({"mindcode":{"inputId":id}})
            .as_object()
            .unwrap()
            .clone(),
    );
    app.update(acp::SessionUpdate::UserMessageChunk(chunk));
    assert!(app.queued.is_empty());
    assert!(matches!(app.entries.last(), Some(Entry::User(text)) if text == "先验证取消收尾"));
    // Nothing is waiting to be delivered any more.
    assert!(!render(&mut app, 80, 24).contains("Accepted"));
    assert_eq!(app.hint, "Working…");
    app.update(acp::SessionUpdate::AgentMessageChunk(
        acp::ContentChunk::new("已接入".into()),
    ));
    assert_eq!(
        app.entries
            .iter()
            .filter(|entry| matches!(entry, Entry::User(_)))
            .count(),
        2
    );
    assert_eq!(app.editor.text(), "下一条草稿");
    let input::Action::Enqueue { id: uncertain, .. } = key(&mut app, KeyCode::Enter) else {
        panic!();
    };
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::SendNow(uncertain)
    );
    app.paste("断线后的草稿");
    app.disconnect("接收结果未知".into());
    assert!(app.queued.front().unwrap().delivery == queue::Delivery::Unknown);
    assert_eq!(app.editor.text(), "断线后的草稿");
}

#[test]
fn delivery_ahead_of_its_acknowledgement_settles_the_status() {
    let mut app = interactive_app();
    app.paste("check the logs first");
    let input::Action::Enqueue { id, .. } = key(&mut app, KeyCode::Enter) else {
        panic!("enqueue");
    };
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::SendNow(id.clone())
    );
    assert_eq!(app.hint, "Sending…");
    let chunk = acp::ContentChunk::new("check the logs first".into()).meta(
        serde_json::json!({"mindcode":{"inputId":id}})
            .as_object()
            .unwrap()
            .clone(),
    );
    app.update(acp::SessionUpdate::UserMessageChunk(chunk));
    assert!(app.queued.is_empty());
    assert_eq!(app.hint, "Working…");
    // The acknowledgement has nothing left to report.
    app.steered(id, Ok(()));
    assert_eq!(app.hint, "Working…");

    // The next message can be sent at once.
    app.paste("then the config");
    let input::Action::Enqueue { id: next, .. } = key(&mut app, KeyCode::Enter) else {
        panic!("enqueue");
    };
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::SendNow(next));
}

#[test]
fn the_enter_after_queuing_sends_the_message_instead_of_confirming_a_new_approval() {
    // The approval may or may not be on screen when the second Enter lands.
    for painted in [true, false] {
        let mut app = interactive_app();
        app.paste("use the other file");
        let input::Action::Enqueue { id, .. } = key(&mut app, KeyCode::Enter) else {
            panic!("enqueue");
        };
        let mut approval = enqueue_permission(&mut app, "write");
        if painted {
            assert!(render(&mut app, 80, 24).contains("$ cargo test"));
        }
        assert_eq!(key(&mut app, KeyCode::Enter), input::Action::SendNow(id));
        assert!(approval.try_recv().is_err());
        assert_eq!(app.permissions.len(), 1);
        assert_eq!(app.hint, "Sending…");
    }

    // A message that cannot be sent now does not confirm the approval either,
    // and the next Enter belongs to the approval again.
    let mut app = interactive_app();
    app.paste("use the other file");
    key(&mut app, KeyCode::Enter);
    app.interactions = false;
    let mut approval = enqueue_permission(&mut app, "write");
    render(&mut app, 80, 24);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(approval.try_recv().is_err());
    assert_eq!(app.queued.len(), 1);
    assert_eq!(app.hint, "Cannot send now; the message stays queued");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(matches!(
        approval.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Selected(choice) if choice.option_id.to_string() == "once"
    ));
}

#[test]
fn the_screen_says_which_of_the_two_an_enter_answers() {
    let mut app = interactive_app();
    app.paste("use the other file");
    key(&mut app, KeyCode::Enter);
    let mut approval = enqueue_permission(&mut app, "write");
    let screen = render(&mut app, 80, 24);
    assert!(
        screen.contains("Enter sends the queued message · approval waits")
            && screen.contains("Enter sends the queued message ─")
            && !screen.contains("approval first"),
        "{screen}"
    );
    assert!(render(&mut app, 40, 14).contains("Enter sends the queued message"));

    // Any key of the panel gives Enter back to the approval, and the screen says so.
    key(&mut app, KeyCode::Tab);
    let screen = render(&mut app, 80, 24);
    assert!(
        screen.contains("Awaiting approval · 1 pending")
            && screen.contains("approval first")
            && !screen.contains("Enter sends the queued message"),
        "{screen}"
    );
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(approval.try_recv().is_ok());
    assert_eq!(app.queued.len(), 1);

    // A refused send-now is not offered again over an approval: the screen
    // would promise the approval while Enter retried the message.
    let mut app = interactive_app();
    app.paste("use the other file");
    let input::Action::Enqueue { id, .. } = key(&mut app, KeyCode::Enter) else {
        panic!("enqueue");
    };
    let mut approval = enqueue_permission(&mut app, "write");
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::SendNow(id.clone())
    );
    app.steered(id, Err("stale run".into()));
    assert!(render(&mut app, 80, 24).contains("Awaiting approval · 1 pending"));
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(approval.try_recv().is_ok());
    assert_eq!(app.queued.len(), 1);
}

#[test]
fn an_approval_for_a_tool_call_that_already_ended_is_not_shown() {
    let mut app = interactive_app();
    app.update(acp::SessionUpdate::ToolCall(
        acp::ToolCall::new("write", "write a.txt").status(acp::ToolCallStatus::Pending),
    ));
    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "write",
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::Failed),
        ),
    ));
    // The request was on its way when the agent withdrew it.
    let mut late = enqueue_permission(&mut app, "write");
    assert_eq!(
        late.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Cancelled
    );
    assert!(app.permissions.is_empty());

    // The same call asked about again is a new call.
    app.update(acp::SessionUpdate::ToolCall(
        acp::ToolCall::new("write", "write a.txt").status(acp::ToolCallStatus::Pending),
    ));
    let mut again = enqueue_permission(&mut app, "write");
    assert!(again.try_recv().is_err());
    assert_eq!(app.permissions.len(), 1);
}

#[test]
fn an_approval_the_agent_no_longer_wants_is_closed() {
    fn ask(
        app: &mut App,
        request_id: &str,
    ) -> tokio::sync::oneshot::Receiver<acp::RequestPermissionOutcome> {
        let meta = serde_json::json!({"mindcode":{"requestId":request_id}});
        let request = permission_request("child-write").meta(meta.as_object().unwrap().clone());
        let (send, receive) = tokio::sync::oneshot::channel();
        app.request_permission(permission::Permission::new(request, send));
        receive
    }
    let mut app = interactive_app();
    app.paste("a draft");
    let mut timed_out = ask(&mut app, "perm-1");
    let mut open = ask(&mut app, "perm-2");
    assert!(render(&mut app, 80, 24).contains("2 pending"));

    // The tool calls of a child agent are not shown: nothing but this
    // notice says that its approval has timed out.
    app.permission_closed("perm-1".into());
    assert_eq!(
        timed_out.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Cancelled
    );
    assert_eq!(app.permissions.len(), 1);
    // An Enter meant for the approval that is gone confirms nothing else.
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(open.try_recv().is_err());

    app.permission_closed("perm-2".into());
    assert!(app.permissions.is_empty());
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(app.queued.is_empty(), "the draft is not sent unseen");

    // A notice that overtakes its request keeps the request from showing.
    app.permission_closed("perm-3".into());
    let mut late = ask(&mut app, "perm-3");
    assert_eq!(
        late.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Cancelled
    );
    let mut next = ask(&mut app, "perm-4");
    assert!(next.try_recv().is_err());
    assert_eq!(app.permissions.len(), 1);
}

#[test]
fn an_approval_is_closed_once_its_tool_call_has_ended() {
    let mut app = interactive_app();
    app.paste("a draft");
    for id in ["write", "other"] {
        app.update(acp::SessionUpdate::ToolCall(
            acp::ToolCall::new(id, "write a.txt").status(acp::ToolCallStatus::Pending),
        ));
    }
    let mut withdrawn = enqueue_permission(&mut app, "write");
    let mut open = enqueue_permission(&mut app, "other");
    assert!(render(&mut app, 80, 24).contains("2 pending"));

    // The agent gave up on the call, as it does when input is sent now.
    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "write",
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::Failed),
        )
        .meta(
            serde_json::json!({"mindcode":{"skipped":true}})
                .as_object()
                .unwrap()
                .clone(),
        ),
    ));
    assert_eq!(
        withdrawn.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Cancelled
    );
    assert_eq!(app.permissions.len(), 1);
    // An Enter meant for the approval that is gone confirms nothing else.
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(open.try_recv().is_err());
    assert!(app.queued.is_empty());

    app.update(acp::SessionUpdate::ToolCallUpdate(
        acp::ToolCallUpdate::new(
            "other",
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::Completed),
        ),
    ));
    assert!(app.permissions.is_empty());
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(app.queued.is_empty(), "the draft is not sent unseen");
    assert_eq!(app.editor.text(), "a draft");
}

#[test]
fn queued_inputs_preserve_order_bound_size_and_pause_after_cancellation() {
    let mut app = interactive_app();
    let mut ids = Vec::new();
    for i in 0..16 {
        app.paste(&format!("message-{i}"));
        let input::Action::Enqueue { id, .. } = key(&mut app, KeyCode::Enter) else {
            panic!("enqueue");
        };
        ids.push(id);
    }
    app.paste("over limit");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.editor.text(), "over limit");
    assert_eq!(app.queued.len(), 16);
    app.queued_started(&ids[0], "message-0".into());
    assert_eq!(app.queued.front().unwrap().id, ids[1]);
    assert_eq!(app.editor.text(), "over limit");
    assert!(matches!(app.entries.last(), Some(Entry::User(text)) if text == "message-0"));
    app.finish(Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)));
    assert!(app.queue_paused);
    app.clear_editor();
    app.paste("/new");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    app.clear_editor();
    app.paste("/resume");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(app.history_picker.is_none());
    app.clear_editor();
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::ResumeQueue);
    assert_eq!(app.queued.len(), 15);
}

#[test]
fn question_layout_snapshots_keep_answers_compact_and_confirmation_visible() {
    for (name, width, height) in [
        ("question_80x24", 80, 24),
        ("question_40x12", 40, 12),
        ("question_32x10", 32, 10),
        ("question_24x8", 24, 8),
    ] {
        let mut app = interactive_app();
        app.paste("等待回答后的原草稿");
        let mut answer = enqueue_question(
            &mut app,
            "请选择验证范围：只运行当前组件，还是验证整个工作区？\n可以补充需要优先检查的行为。",
        );
        app.paste("先验证当前组件\n再运行工作区回归");
        snapshot(&mut app, name, width, height);
        let screen = render(&mut app, width, height);
        let popup = app.popups.last().unwrap();
        assert_eq!(popup.area.height, 5);
        assert!(popup.content.is_empty());
        assert!(screen
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap()
            .contains("0K / 256K (0%)"));
        if app.questions.front().unwrap().visible {
            assert!(screen.contains("Esc"), "{screen}");
            key(&mut app, KeyCode::Enter);
            assert_eq!(
                answer.try_recv().unwrap(),
                Some("先验证当前组件\n再运行工作区回归".into())
            );
        } else {
            key(&mut app, KeyCode::Enter);
            assert!(answer.try_recv().is_err());
        }
        assert_eq!(app.editor.text(), "等待回答后的原草稿");
    }
}

#[test]
fn question_details_scroll_above_the_compact_card_while_waiting() {
    let mut app = interactive_app();
    for index in 0..40 {
        app.push(Entry::Assistant(format!("消息 {index}")));
    }
    let description = format!("说明起点\n\n{}说明终点", "完整说明段落。\n\n".repeat(30));
    let (send, mut answer) = tokio::sync::oneshot::channel();
    app.request_question(
        interaction::Question::new(app.run.clone().unwrap(), "问题正文".into(), send).with_options(
            vec![
                interaction::QuestionOption {
                    label: "当前组件".into(),
                    description,
                },
                interaction::QuestionOption {
                    label: "整个工作区".into(),
                    description: "最后一个选项说明".into(),
                },
            ],
        ),
    );
    let screen = render(&mut app, 80, 24);
    let popup = *app.popups.last().unwrap();
    assert_eq!(popup.area.height, 8);
    let above = screen
        .lines()
        .take(popup.area.y as usize)
        .collect::<Vec<_>>()
        .join("\n");
    let inside = screen
        .lines()
        .skip(popup.area.y as usize)
        .take(popup.area.height as usize)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(above.contains("最后一个选项说明"), "{screen}");
    assert!(
        inside.contains("1. 当前组件") && inside.contains("2. 整个工作区"),
        "{screen}"
    );
    assert!(
        !inside.contains("问题正文") && !inside.contains("说明"),
        "{screen}"
    );
    let bottom = app.scroll;
    let area = app.transcript_area;
    let mut seen = String::new();
    for _ in 0..50 {
        seen.push_str(&render(&mut app, 80, 24));
        mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    }
    for text in ["问题正文", "说明起点", "说明终点"] {
        assert!(seen.contains(text), "missing {text}");
    }
    for _ in 0..50 {
        mouse(&mut app, MouseEventKind::ScrollDown, area.x, area.y);
        render(&mut app, 80, 24);
    }
    assert_eq!(app.scroll, bottom);
    assert!(app.follow);
    key(&mut app, KeyCode::Esc);
    render(&mut app, 80, 24);
    assert_eq!(app.scroll, bottom);
    app.reopen_question();
    render(&mut app, 80, 24);
    assert_eq!(app.scroll, bottom);
    assert_eq!(app.transcript_area, area);
    assert!(answer.try_recv().is_err());
}

#[test]
fn permission_reasons_never_hide_actual_write_command_or_mcp_parameters() {
    for (raw, expected) in [
        (
            serde_json::json!({"path":"config.toml","content":"new_value = true"}),
            vec!["config.toml", "new_value = true"],
        ),
        (
            serde_json::json!({"command":"cargo test","cwd":"/workspace/subdir","operation":"start","stdin":"answer","process_id":"proc-1"}),
            vec![
                "$ cargo test",
                "/workspace/subdir",
                "start",
                "answer",
                "proc-1",
            ],
        ),
        (
            serde_json::json!({"target":"production","changes":{"enabled":true}}),
            vec!["production", "enabled"],
        ),
        (
            serde_json::json!({"path":"lib.rs","old_text":"old","new_text":"new"}),
            vec!["lib.rs", "old", "new"],
        ),
    ] {
        let mut request = permission_request("actual");
        request.tool_call.fields.raw_input = Some(raw);
        request.tool_call.fields.content = Some(vec![acp::ToolCallContent::Content(
            acp::Content::new(acp::ContentBlock::from("需要本次批准")),
        )]);
        let (send, _receive) = tokio::sync::oneshot::channel();
        let mut permission = permission::Permission::new(request, send);
        permission.prepare(80);
        let text = permission
            .rendered
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("需要本次批准"), "{text}");
        for expected in expected {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
    }
}

#[test]
fn late_delivery_ack_cannot_change_a_new_sessions_queue_or_draft() {
    let mut app = interactive_app();
    app.paste("相同内容");
    let input::Action::Enqueue { id: old, .. } = key(&mut app, KeyCode::Enter) else {
        panic!();
    };
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::SendNow(old.clone())
    );
    app.new_session("next-session".into(), "model".into());
    app.begin("new task".into());
    app.set_run(Some(interaction::RunIdentity {
        task_id: "next-task".into(),
        run_number: 1,
    }));
    app.paste("相同内容");
    let input::Action::Enqueue { id: next, .. } = key(&mut app, KeyCode::Enter) else {
        panic!();
    };
    assert_ne!(next, old);
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::SendNow(next.clone())
    );
    app.paste("新草稿");
    app.steered(old, Ok(()));
    assert_eq!(app.pending_steer, Some(next.clone()));
    assert_eq!(app.editor.text(), "新草稿");
    app.new_session("another-session".into(), "model".into());
    app.steered(next, Ok(()));
    assert_eq!(app.editor.text(), "新草稿");
    assert!(app.entries.is_empty() && app.queued.is_empty());
}

fn history_chunk(user: bool, index: u64, text: &str, feedback: bool) -> acp::SessionNotification {
    let mut mindcode = serde_json::json!({"messageIndex":index});
    if feedback {
        mindcode["kind"] = "completion_feedback".into();
    }
    let chunk = acp::ContentChunk::new(text.into()).meta(
        serde_json::json!({"mindcode":mindcode})
            .as_object()
            .unwrap()
            .clone(),
    );
    acp::SessionNotification::new(
        "saved",
        if user {
            acp::SessionUpdate::UserMessageChunk(chunk)
        } else {
            acp::SessionUpdate::AgentMessageChunk(chunk)
        },
    )
}

#[test]
fn restored_history_preserves_message_boundaries_tools_and_draft_before_new_input() {
    let mut app = App::new("workspace".into());
    app.new_session("old".into(), "model".into());
    app.push(Entry::User("old view".into()));
    app.paste("kept draft");
    let history = vec![
        history_chunk(true, 1, "one ", false),
        history_chunk(true, 1, "user", false),
        history_chunk(true, 2, "second user", false),
        history_chunk(false, 3, "first answer", false),
        history_chunk(false, 4, "second answer", false),
        acp::SessionNotification::new(
            "saved",
            acp::SessionUpdate::ToolCall(
                acp::ToolCall::new("history:5:0", "read README")
                    .kind(acp::ToolKind::Read)
                    .status(acp::ToolCallStatus::Completed),
            ),
        ),
        history_chunk(false, 6, "验证未通过：", true),
        history_chunk(false, 6, "test failed", true),
    ];
    app.activate("saved".into(), "restored model".into(), true, true, history);
    assert_eq!(app.phase, Phase::Ready);
    assert_eq!(app.session_id, "saved");
    assert_eq!(app.editor.text(), "kept draft");
    assert_eq!(app.entries.len(), 6);
    assert!(matches!(&app.entries[0], Entry::User(text) if text == "one user"));
    assert!(matches!(&app.entries[1], Entry::User(text) if text == "second user"));
    assert!(matches!(&app.entries[2], Entry::Assistant(text) if text == "first answer"));
    assert!(matches!(&app.entries[3], Entry::Assistant(text) if text == "second answer"));
    assert!(
        matches!(&app.entries[4], Entry::Tool(tool) if tool.status == acp::ToolCallStatus::Completed)
    );
    assert!(matches!(&app.entries[5], Entry::Notice(text) if text == "验证未通过：test failed"));
    app.begin("explicit initial prompt".into());
    assert_eq!(app.entries.len(), 7);
    assert!(matches!(&app.entries[6], Entry::User(text) if text == "explicit initial prompt"));
    assert_eq!(app.editor.text(), "kept draft");
}

#[test]
fn restored_failure_notices_keep_their_position_and_do_not_merge() {
    let mut app = App::new("workspace".into());
    let history = vec![
        history_chunk(true, 0, "first", false),
        history_chunk(false, 2, "network failure", true),
        history_chunk(false, 3, "another failure", true),
        history_chunk(true, 1, "second", false),
    ];
    app.activate("saved".into(), "model".into(), true, true, history);
    assert_eq!(app.entries.len(), 4);
    assert!(matches!(&app.entries[0], Entry::User(text) if text == "first"));
    assert!(matches!(&app.entries[1], Entry::Notice(text) if text == "network failure"));
    assert!(matches!(&app.entries[2], Entry::Notice(text) if text == "another failure"));
    assert!(matches!(&app.entries[3], Entry::User(text) if text == "second"));
}

#[test]
fn resume_requires_list_and_load_capabilities_and_rejects_arguments() {
    let mut app = App::new("workspace".into());
    app.new_session("old".into(), "model".into());
    app.push(Entry::User("old history".into()));
    app.paste("/resume saved");
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.phase, Phase::Ready);
    assert!(!slash::catalog(false, &[], false, app.command_support())
        .iter()
        .any(|item| item.name == "resume"));
    for (load, list) in [(false, false), (true, false), (false, true)] {
        app.load_session = load;
        app.list_sessions = list;
        assert_eq!(app.resume_command(""), input::Action::None);
        assert!(app.history_picker.is_none());
        assert!(!slash::catalog(false, &[], false, app.command_support())
            .iter()
            .any(|item| item.name == "resume"));
    }
    app.load_session = true;
    app.list_sessions = true;
    for input in [
        "/resume saved-1",
        "/resume ../bad",
        "/resume two words",
        "/resume 中文",
    ] {
        app.editor.set_text(input);
        assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
        assert_eq!(app.editor.text(), input);
        assert_eq!(app.phase, Phase::Ready);
        assert!(app.history_picker.is_none());
    }
    app.editor.set_text("/resume");
    app.phase = Phase::Running;
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    app.phase = Phase::Ready;
    let input::Action::ListSessions(request) = key(&mut app, KeyCode::Enter) else {
        panic!("open picker");
    };
    app.sessions_listed(
        request,
        Ok(vec![acp::SessionInfo::new("saved-1", "workspace")]),
    );
    render(&mut app, 80, 24);
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::LoadSession("saved-1".into())
    );
    assert_eq!(app.phase, Phase::Connecting);
    assert_eq!(app.editor.text(), "/resume");
    assert_eq!(app.session_id, "old");
    assert!(matches!(&app.entries[0], Entry::User(text) if text == "old history"));
    app.session_error("missing".into());
    assert!(app.pending_resume.is_none());
    assert_eq!(app.editor.text(), "/resume");
    assert_eq!(app.session_id, "old");
}

fn resume_picker() -> (App, u64) {
    let mut app = App::new("/workspace".into());
    app.activate("current".into(), "model".into(), true, false, Vec::new());
    app.list_sessions = true;
    app.push(Entry::User("原会话记录".into()));
    app.paste("/resume");
    let input::Action::ListSessions(request) = key(&mut app, KeyCode::Enter) else {
        panic!("history picker must request sessions");
    };
    (app, request)
}

fn history_entries(count: usize) -> Vec<acp::SessionInfo> {
    (0..count)
        .map(|index| {
            acp::SessionInfo::new(format!("saved-{index}"), "/workspace")
                .title(format!("历史任务 {index}"))
                .updated_at("2026-11-12T01:00:00Z")
        })
        .collect()
}

#[test]
fn resume_picker_selects_history_only_after_a_fresh_visible_confirmation() {
    let (mut app, request) = resume_picker();
    assert!(render(&mut app, 80, 24).contains("Loading saved sessions"));
    assert_eq!(app.phase, Phase::Ready);
    let mut sessions = history_entries(12);
    sessions.extend([
        acp::SessionInfo::new("current", "/workspace"),
        acp::SessionInfo::new("foreign", "/other"),
        acp::SessionInfo::new("../invalid", "/workspace"),
    ]);
    app.sessions_listed(request, Ok(sessions));
    assert_eq!(app.history_picker.as_ref().unwrap().sessions.len(), 12);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    let screen = render(&mut app, 80, 24);
    assert!(
        screen.contains("Resume a session")
            && screen.contains("历史任务 0")
            && screen.contains("saved-0")
    );
    key(&mut app, KeyCode::Down);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    render(&mut app, 80, 24);
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        assert_eq!(
            app.key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                kind
            )),
            input::Action::None
        );
    }
    assert_eq!(
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
        input::Action::None
    );
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::LoadSession("saved-1".into())
    );
    assert_eq!(app.session_id, "current");
    assert!(matches!(&app.entries[0], Entry::User(text) if text == "原会话记录"));
    assert_eq!(app.editor.text(), "/resume");
    let history = vec![acp::SessionNotification::new(
        "saved-1",
        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new("选中的历史".into())),
    )];
    app.activate("saved-1".into(), "model".into(), true, true, history);
    assert_eq!(app.session_id, "saved-1");
    assert!(app.history_picker.is_none() && app.editor.text().is_empty());
    assert!(matches!(&app.entries[0], Entry::User(text) if text == "选中的历史"));
}

#[test]
fn resume_picker_cancellation_stale_replies_and_failures_preserve_the_session() {
    let (mut app, first) = resume_picker();
    key(&mut app, KeyCode::Esc);
    assert!(app.history_picker.is_none() && !app.slash.open);
    assert_eq!(app.editor.text(), "/resume");
    app.editor.set_text("取消后可继续发送");
    assert_eq!(
        key(&mut app, KeyCode::Enter),
        input::Action::Prompt("取消后可继续发送".into())
    );
    app.editor.set_text("/resume");
    let input::Action::ListSessions(second) = key(&mut app, KeyCode::Enter) else {
        panic!("reopen picker");
    };
    app.sessions_listed(first, Ok(history_entries(1)));
    assert!(app.history_picker.as_ref().unwrap().loading);
    app.sessions_listed(second, Err("磁盘不可读".into()));
    assert!(render(&mut app, 80, 24).contains("磁盘不可读"));
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(app.session_id, "current");
    assert_eq!(app.editor.text(), "/resume");
    key(&mut app, KeyCode::Esc);
    app.editor.set_text("/resume ");
    let input::Action::ListSessions(third) = key(&mut app, KeyCode::Enter) else {
        panic!("open empty picker");
    };
    app.sessions_listed(third, Ok(Vec::new()));
    assert!(render(&mut app, 80, 24).contains("No other saved sessions"));
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert!(matches!(&app.entries[0], Entry::User(text) if text == "原会话记录"));
}

#[test]
fn resume_picker_supports_long_lists_mouse_and_small_viewports() {
    let (mut app, request) = resume_picker();
    app.sessions_listed(request, Ok(history_entries(30)));
    for index in 0..40 {
        app.push(Entry::Assistant(format!("消息 {index}")));
    }
    render(&mut app, 80, 24);
    let area = app.popups.last().unwrap().content;
    let popup = app.popups.last().unwrap().area;
    let prompt = crate::presentation::chrome::AgentViewLayout::compute(
        ratatui::layout::Rect::new(0, 0, 80, 24),
        1,
    )
    .prompt;
    assert_eq!(popup.x, prompt.x);
    assert_eq!(popup.bottom() + 1, prompt.y);
    let history = app.transcript_area;
    let before = app.scroll;
    mouse(&mut app, MouseEventKind::ScrollUp, history.x, history.y);
    assert_eq!(app.scroll, before - 3);
    let scroll = app.scroll;
    mouse(&mut app, MouseEventKind::ScrollDown, area.x, area.y);
    assert_eq!(app.history_picker.as_ref().unwrap().selected, 1);
    assert_eq!(app.scroll, scroll);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    key(&mut app, KeyCode::End);
    let screen = render(&mut app, 40, 12);
    assert!(screen.contains("历史任务 29"), "{screen}");
    render(&mut app, 24, 8);
    assert!(!app.history_picker.as_ref().unwrap().visible);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    render(&mut app, 120, 40);
    assert!(app.history_picker.as_ref().unwrap().visible);
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::PageDown);
    assert_eq!(app.history_picker.as_ref().unwrap().selected, 5);
    key(&mut app, KeyCode::Esc);
    assert!(app.history_picker.is_none());
    assert_eq!(app.session_id, "current");
    assert_eq!(app.editor.text(), "/resume");
}

#[test]
fn resume_success_consumes_only_the_command_draft_that_started_it() {
    let (mut app, request) = resume_picker();
    app.sessions_listed(request, Ok(history_entries(1)));
    render(&mut app, 80, 24);
    assert!(matches!(
        key(&mut app, KeyCode::Enter),
        input::Action::LoadSession(_)
    ));
    app.editor.set_text("new draft typed while loading");
    app.activate("saved-0".into(), "model".into(), true, true, vec![]);
    assert_eq!(app.editor.text(), "new draft typed while loading");
    assert!(app.pending_resume.is_none());
    app.editor.set_text("startup draft");
    app.activate("another".into(), "model".into(), true, true, vec![]);
    assert_eq!(app.editor.text(), "startup draft");
}

/// Screen cell of the first character of `needle` in the transcript.
fn cell_of(app: &App, needle: &str) -> (u16, u16) {
    let (row, column) = app
        .rendered
        .iter()
        .enumerate()
        .find_map(|(row, line)| {
            let text = line.to_string();
            text.find(needle).map(|at| (row, text[..at].width()))
        })
        .unwrap_or_else(|| panic!("{needle} is not in the transcript"));
    (
        app.transcript_area.x + column as u16,
        app.transcript_area.y + (row - app.scroll) as u16,
    )
}

/// Drags from the first character of `from` to the last of `to` and returns what the release copied.
fn drag(app: &mut App, from: &str, to: &str) -> Option<String> {
    let (column, row) = cell_of(app, from);
    mouse(app, MouseEventKind::Down(MouseButton::Left), column, row);
    let (column, row) = cell_of(app, to);
    let column = column + to.width() as u16 - 1;
    mouse(app, MouseEventKind::Drag(MouseButton::Left), column, row);
    mouse(app, MouseEventKind::Up(MouseButton::Left), column, row);
    app.copy_request.take()
}

const REPLY: &str = "## 标题\n**重点** 与 `inline` 文字\n\n- 项目一\n- 项目 **二**\n\n```rust\nlet count = 4;\nlet total = count + 1;\n```\n\n| 工具 | 状态 |\n|---|---|\n| read | 完成 |\n\n结尾段落";

#[test]
fn dragging_across_lines_of_a_reply_copies_its_markdown_source() {
    let mut app = App::new("test".into());
    app.push(Entry::Assistant(REPLY.into()));
    render(&mut app, 80, 40);
    for (from, to, copied) in [
        ("标题", "结尾段落", REPLY),
        (
            "标题",
            "项目 二",
            "## 标题\n**重点** 与 `inline` 文字\n\n- 项目一\n- 项目 **二**",
        ),
        // A paragraph is one block, however far into it the drag started.
        ("inline", "项目一", "**重点** 与 `inline` 文字\n\n- 项目一"),
        (
            "项目一",
            "let total = count + 1;",
            "- 项目一\n- 项目 **二**\n\n```rust\nlet count = 4;\nlet total = count + 1;\n```",
        ),
        (
            "count = 4",
            "total",
            "```rust\nlet count = 4;\nlet total = count + 1;\n```",
        ),
        (
            "let total",
            "read",
            "let total = count + 1;\n```\n\n| 工具 | 状态 |\n|---|---|\n| read | 完成 |",
        ),
        (
            "工具",
            "完成",
            "| 工具 | 状态 |\n|---|---|\n| read | 完成 |",
        ),
    ] {
        assert_eq!(
            drag(&mut app, from, to).as_deref(),
            Some(copied),
            "{from} to {to}"
        );
    }
    // Backwards is the same selection.
    assert_eq!(
        drag(&mut app, "项目一", "标题").as_deref(),
        Some("## 标题\n**重点** 与 `inline` 文字\n\n- 项目一")
    );
}

#[test]
fn dragging_inside_one_line_copies_the_cells_and_joins_wrapped_rows() {
    let mut app = App::new("test".into());
    let filler = "x".repeat(60);
    app.push(Entry::Assistant(format!(
        "头 **重点** 与 `inline` 尾\n\nalpha **beta** {filler} omega"
    )));
    app.push(Entry::User(format!("问题 {filler} 结束")));
    render(&mut app, 40, 40);
    assert_eq!(
        drag(&mut app, "重点", "inline").as_deref(),
        Some("重点 与 inline")
    );
    // The line is wider than the transcript, so it spans rows.
    let (_, first) = cell_of(&app, "beta");
    let (_, last) = cell_of(&app, "omega");
    assert!(last > first);
    assert_eq!(
        drag(&mut app, "beta", "omega"),
        Some(format!("beta {filler} omega"))
    );
    assert_eq!(
        drag(&mut app, "问题", "结束"),
        Some(format!("问题 {filler} 结束"))
    );
}

#[test]
fn dragging_wrapped_edit_code_excludes_visual_gutters_and_keeps_source_spaces() {
    let code = format!(
        "    let value = \"abcdefg    中文🦀 {}END\";",
        "x".repeat(100)
    );
    for width in [40, 80] {
        let mut app = App::new("test".into());
        app.update(acp::SessionUpdate::ToolCall(
            acp::ToolCall::new("edit", "edit src/main.rs")
                .kind(acp::ToolKind::Edit)
                .status(acp::ToolCallStatus::Completed)
                .raw_input(serde_json::json!({
                    "path":"src/main.rs", "old_text":"before\n", "new_text":format!("{code}\n"),
                })),
        ));
        app.expand(Some(true));
        render(&mut app, width, 60);
        let first = app
            .rendered
            .iter()
            .position(|line| line.to_string().contains("    let value"))
            .unwrap();
        let last = (first + 1..app.rendered.len())
            .take_while(|row| app.rendered_meta[*row].continued)
            .last()
            .unwrap();
        assert_eq!(app.rendered_meta[first].copy_padding, 0);
        assert!((first + 1..=last).all(|row| app.rendered_meta[row].copy_padding > 0));
        let first_text = app.rendered[first].to_string();
        let offset = first_text.find("    let value").unwrap();
        let area = app.transcript_area;
        let start = (
            area.x + first_text[..offset].width() as u16,
            area.y + (first - app.scroll) as u16,
        );
        let end = (
            area.x + app.rendered[last].width() as u16 - 1,
            area.y + (last - app.scroll) as u16,
        );
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            start.0,
            start.1,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            end.0,
            end.1,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            end.0,
            end.1,
        );
        assert_eq!(app.copy_request.take().as_deref(), Some(code.as_str()));

        // Starting on the next row's visual gutter keeps the source's own spaces.
        let remainder = code.strip_prefix(&first_text[offset..]).unwrap();
        if width == 40 {
            assert!(remainder.starts_with("    中文"));
        }
        let start = (
            area.x + selection::PREFIX,
            area.y + (first + 1 - app.scroll) as u16,
        );
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            start.0,
            start.1,
        );
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            end.0,
            end.1,
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            end.0,
            end.1,
        );
        assert_eq!(app.copy_request.take().as_deref(), Some(remainder));
    }
}

#[test]
fn dragging_across_entries_copies_shown_text_and_reply_source() {
    let mut app = App::new("test".into());
    app.push(Entry::User("第一问\n第二行".into()));
    app.push(Entry::Assistant("# 答\n\n- 甲\n- 乙".into()));
    app.update(acp::SessionUpdate::ToolCall(
        acp::ToolCall::new("call", "command cargo test")
            .status(acp::ToolCallStatus::Completed)
            .raw_output(serde_json::json!({"output": "line one\nline two"})),
    ));
    app.selected = 2;
    app.expand(Some(true));
    app.push(Entry::Notice("提示 文字".into()));
    render(&mut app, 80, 40);
    assert_eq!(
        drag(&mut app, "二行", "乙").as_deref(),
        Some("二行\n# 答\n\n- 甲\n- 乙")
    );
    assert_eq!(
        drag(&mut app, "甲", "line two").as_deref(),
        Some("- 甲\n- 乙\nRun cargo test  Done\nOutput\nline one\nline two")
    );
    assert_eq!(
        drag(&mut app, "line one", "提示").as_deref(),
        Some("line one\nline two\n提示")
    );
    // The margin, the marker column and the padding around a message are not text.
    let area = app.transcript_area;
    assert!(area.x > 0);
    let (_, row) = cell_of(&app, "第一问");
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        0,
        row - 1,
    );
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        area.right(),
        row,
    );
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        area.right(),
        row,
    );
    assert_eq!(app.copy_request.take().as_deref(), Some("第一问"));
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        area.x,
        row - 1,
    );
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 3,
        row - 1,
    );
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        area.x + 3,
        row - 1,
    );
    assert!(app.copy_request.is_none() && app.selection.is_none());
}

#[test]
fn reply_source_lines_stay_aligned_after_multi_line_math() {
    let source = "前文 \\(a+b\\)\n\n\\[\nx = 1\n\\]\n\n## 后标题\n- 末项";
    let mut app = App::new("test".into());
    app.push(Entry::Assistant(source.into()));
    render(&mut app, 80, 40);
    assert_eq!(
        drag(&mut app, "后标题", "末项").as_deref(),
        Some("## 后标题\n- 末项")
    );
    assert_eq!(
        drag(&mut app, "x = 1", "后标题").as_deref(),
        Some("\\[\nx = 1\n\\]\n\n## 后标题")
    );
    assert_eq!(drag(&mut app, "前文", "末项").as_deref(), Some(source));
}

#[test]
fn selection_takes_wide_characters_whole_and_marks_the_copied_cells() {
    let mut app = App::new("test".into());
    app.push(Entry::User("中文🦀宽字符 abc".into()));
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
    let (column, row) = cell_of(&app, "中文");
    // From the second cell of 中 to the first cell of 🦀.
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        column + 1,
        row,
    );
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        column + 4,
        row,
    );
    terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
    let selected = crate::presentation::theme::Theme::current().bg_visual;
    let marked: Vec<_> = (0..80)
        .filter(|x| terminal.backend().buffer()[(*x, row)].bg == selected)
        .collect();
    // The backend draws a wide character into its first cell only.
    assert_eq!(marked, vec![column, column + 2, column + 4]);
    assert!(app.copy_request.is_none());
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        column + 4,
        row,
    );
    assert_eq!(app.copy_request.take().as_deref(), Some("中文🦀"));
    // The selection stays marked until a click or Esc.
    assert!(app.selection_span().is_some());
    assert_eq!(key(&mut app, KeyCode::Esc), input::Action::None);
    assert!(app.selection.is_none());
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        column,
        row,
    );
    mouse(&mut app, MouseEventKind::Up(MouseButton::Left), column, row);
    assert!(app.copy_request.is_none() && app.selection.is_none());
}

#[test]
fn selection_is_not_started_or_continued_under_a_panel() {
    let mut app = interactive_app();
    app.push(Entry::Assistant("可以选择的回复".into()));
    render(&mut app, 80, 24);
    let (column, row) = cell_of(&app, "可以");
    app.dialog = Some(state::Dialog {
        title: "帮助".into(),
        text: "说明".into(),
        scroll: 0,
    });
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        column,
        row,
    );
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        column + 4,
        row,
    );
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        column + 4,
        row,
    );
    assert!(app.selection.is_none() && app.copy_request.is_none());
    app.dialog = None;
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        column,
        row,
    );
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        column + 4,
        row,
    );
    let _answer = enqueue_question(&mut app, "确认范围？");
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        column + 4,
        row,
    );
    assert!(app.selection.is_none() && app.copy_request.is_none());
}

#[test]
fn ctrl_c_copies_a_selection_again_before_it_reaches_the_task() {
    let mut app = interactive_app();
    app.push(Entry::Assistant("正在输出的回复".into()));
    render(&mut app, 80, 24);
    assert_eq!(
        drag(&mut app, "正在", "回复").as_deref(),
        Some("正在输出的回复")
    );
    assert_eq!(ctrl_c(&mut app), input::Action::None);
    assert_eq!(app.copy_request.take().as_deref(), Some("正在输出的回复"));
    assert!(app.selection.is_none() && app.stop_menu.is_none());
    assert_eq!(ctrl_c(&mut app), input::Action::None);
    assert!(app.stop_menu.is_some() && app.copy_request.is_none());
    assert_eq!(app.phase, Phase::Running);

    // Esc drops a selection without copying it again.
    let mut app = interactive_app();
    app.push(Entry::Assistant("正在输出的回复".into()));
    render(&mut app, 80, 24);
    drag(&mut app, "正在", "回复");
    assert_eq!(key(&mut app, KeyCode::Esc), input::Action::None);
    assert!(app.selection.is_none() && app.copy_request.is_none());
}

#[test]
fn ctrl_c_offers_to_cancel_the_task_or_leave_it_running() {
    let mut app = interactive_app();
    app.paste("草稿");
    assert_eq!(ctrl_c(&mut app), input::Action::None);
    let screen = render(&mut app, 80, 24);
    assert!(screen.contains("› 1 Cancel task"), "{screen}");
    assert!(screen.contains("  2 Run in background"), "{screen}");
    assert!(screen.contains("草稿"), "{screen}");
    let popup = app.popups.last().unwrap().area;
    let prompt = crate::presentation::chrome::AgentViewLayout::compute(
        ratatui::layout::Rect::new(0, 0, 80, 24),
        1,
    )
    .prompt;
    assert_eq!(popup.x, prompt.x);
    assert_eq!(popup.bottom() + 1, prompt.y);
    // Neither Ctrl+C again nor Esc chooses anything.
    assert_eq!(ctrl_c(&mut app), input::Action::None);
    assert!(app.stop_menu.is_some());
    assert_eq!(key(&mut app, KeyCode::Esc), input::Action::None);
    assert!(app.stop_menu.is_none());
    assert_eq!(app.phase, Phase::Running);
    assert_eq!(app.editor.text(), "草稿");
    assert!(!render(&mut app, 80, 24).contains("Cancel task"));

    // Enter confirms only a choice that is on screen.
    ctrl_c(&mut app);
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    for (width, height) in [(20, 6), (24, 8)] {
        render(&mut app, width, height);
        assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    }
    assert_eq!(app.phase, Phase::Running);
    render(&mut app, 80, 24);
    key(&mut app, KeyCode::Down);
    assert!(render(&mut app, 80, 24).contains("› 2 Run in background"));
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::Quit);

    for choose in [KeyCode::Up, KeyCode::Char('2')] {
        let mut app = interactive_app();
        ctrl_c(&mut app);
        render(&mut app, 80, 24);
        key(&mut app, choose);
        assert_eq!(key(&mut app, KeyCode::Enter), input::Action::Quit);
    }

    let mut app = interactive_app();
    ctrl_c(&mut app);
    render(&mut app, 80, 24);
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Char('1'));
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::Cancel);
    assert_eq!(app.phase, Phase::Cancelling);
    // A task that is already stopping has nothing left to choose.
    assert_eq!(ctrl_c(&mut app), input::Action::None);
    assert!(app.stop_menu.is_none());

    // The menu ends with the task, and an idle session does not open it.
    let mut app = interactive_app();
    ctrl_c(&mut app);
    app.finish(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)));
    assert!(!render(&mut app, 80, 24).contains("Cancel task"));
    assert_eq!(key(&mut app, KeyCode::Enter), input::Action::None);
    assert_eq!(ctrl_c(&mut app), input::Action::None);
    assert!(app.stop_menu.is_none());
    assert!(app.hint.contains("Ctrl+D"));
}

#[test]
fn the_stop_menu_opens_over_an_approval_and_esc_leaves_the_approval_pending() {
    let mut app = interactive_app();
    let mut response = enqueue_permission(&mut app, "one");
    render(&mut app, 80, 24);
    assert_eq!(ctrl_c(&mut app), input::Action::None);
    let screen = render(&mut app, 80, 24);
    assert!(screen.contains("› 1 Cancel task"), "{screen}");
    // The first Esc belongs to the menu, not to the approval under it.
    assert_eq!(key(&mut app, KeyCode::Esc), input::Action::None);
    assert!(response.try_recv().is_err());
    assert_eq!(app.permissions.len(), 1);
    assert_eq!(cancel(&mut app), input::Action::Cancel);
    assert_eq!(
        response.try_recv().unwrap(),
        acp::RequestPermissionOutcome::Cancelled
    );
}

#[test]
fn selection_follows_its_text_while_the_transcript_changes_and_ends_with_the_width() {
    let mut app = interactive_app();
    app.update(acp::SessionUpdate::ToolCall(
        acp::ToolCall::new("call", "command cargo test")
            .raw_output(serde_json::json!({"output": "one\ntwo\nthree"})),
    ));
    app.update(acp::SessionUpdate::AgentMessageChunk(
        acp::ContentChunk::new("开头一行\n\n第二".into()),
    ));
    render(&mut app, 80, 40);
    let (column, row) = cell_of(&app, "开头");
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        column,
        row,
    );
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        column + 3,
        row,
    );
    assert_eq!(app.selection_text().as_deref(), Some("开头"));
    // The reply streams on under the drag.
    app.update(acp::SessionUpdate::AgentMessageChunk(
        acp::ContentChunk::new("段继续\n\n- 新的列表".into()),
    ));
    render(&mut app, 80, 40);
    assert_eq!(app.selection_text().as_deref(), Some("开头"));
    // The card above grows by its output.
    app.selected = 1;
    app.expand(Some(true));
    render(&mut app, 80, 40);
    assert_eq!(cell_of(&app, "开头").1, row + 4);
    assert_eq!(app.selection_text().as_deref(), Some("开头"));
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        column + 3,
        row + 4,
    );
    assert_eq!(app.copy_request.take().as_deref(), Some("开头"));
    render(&mut app, 60, 40);
    assert!(app.selection.is_none());
    assert_eq!(drag(&mut app, "开头", "一行").as_deref(), Some("开头一行"));
    app.new_session("next".into(), "model".into());
    assert!(app.selection.is_none());
}

#[test]
fn a_drag_stops_at_the_transcript_edge_and_scrolls_while_it_rests_there() {
    let mut app = App::new("test".into());
    for index in 0..40 {
        app.push(Entry::Assistant(format!("历史消息 {index}")));
    }
    render(&mut app, 80, 24);
    let area = app.transcript_area;
    let bottom = app.scroll;
    let middle = area.y + area.height / 2;
    mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        area.x + 6,
        middle,
    );
    // Holding the button without moving does not scroll.
    for _ in 0..10 {
        app.tick();
    }
    assert_eq!(app.scroll, bottom);
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        area.right() + 5,
        area.y - 1,
    );
    let head = app.selection.as_ref().unwrap().head;
    assert_eq!(head, (bottom, area.width - 1));
    assert!(!app.follow);
    for step in 1..=3 {
        app.tick();
        app.tick();
        assert_eq!(app.scroll, bottom - (step - 1));
        app.tick();
        assert_eq!(app.scroll, bottom - step);
        assert_eq!(app.selection.as_ref().unwrap().head.0, bottom - step);
    }
    // Back inside, the drag no longer scrolls.
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 6,
        middle,
    );
    for _ in 0..10 {
        app.tick();
    }
    assert_eq!(app.scroll, bottom - 3);
    // Far below the transcript it scrolls faster, and stops at the end.
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 6,
        area.bottom() + 5,
    );
    for _ in 0..3 {
        app.tick();
    }
    assert_eq!(app.scroll, bottom);
    for _ in 0..10 {
        app.tick();
    }
    assert_eq!(app.scroll, bottom);
    assert_eq!(
        app.selection.as_ref().unwrap().head.0,
        app.rendered.len() - 1
    );
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        area.x + 6,
        area.bottom() + 5,
    );
    assert!(app.copy_request.take().is_some());
    assert!(app.follow);
    mouse(&mut app, MouseEventKind::ScrollUp, area.x, area.y);
    let scrolled = app.scroll;
    for _ in 0..10 {
        app.tick();
    }
    assert_eq!(app.scroll, scrolled);
}

#[test]
fn wrapped_rows_know_their_line_and_osc52_asks_the_terminal_for_the_clipboard() {
    let rows = crate::presentation::text::plain_rows("abcdef\ngh", 4, Default::default());
    assert_eq!(
        rows.iter()
            .map(|row| (row.line.to_string(), row.source, row.continued))
            .collect::<Vec<_>>(),
        vec![
            ("abcd".to_owned(), 0, false),
            ("ef".to_owned(), 0, true),
            ("gh".to_owned(), 1, false)
        ]
    );
    assert_eq!(clipboard::osc52("hi 中", false), "\x1b]52;c;aGkg5Lit\x07");
    assert_eq!(
        clipboard::osc52("hi 中", true),
        "\x1bPtmux;\x1b\x1b]52;c;aGkg5Lit\x07\x1b\\"
    );
}
