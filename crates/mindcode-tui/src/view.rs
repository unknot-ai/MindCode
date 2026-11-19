use crate::presentation::{
    chrome::{AgentViewLayout, StatusBar, TurnStatus},
    panels,
    prompt::{self, Prompt},
    text,
    theme::Theme,
};
use crate::{
    popup::{Kind, Region},
    selection::{cells, RowMeta, PREFIX},
    state::{clean, App, DiffPreview, Entry, Phase, ToolEntry},
};
use agent_client_protocol::ToolCallStatus;
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
    Frame,
};
use unicode_width::UnicodeWidthStr;

pub(crate) fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let area = frame.area();
    if let Some(login) = app.login.as_mut() {
        login.visible = false;
    }
    if let Some(picker) = app.history_picker.as_mut() {
        picker.visible = false;
    }
    app.transcript_area = Rect::default();
    app.transcript_padding = 0;
    app.popups.clear();
    app.question_pending_area = Rect::default();
    app.approval_visible = false;
    if let Some(picker) = app.picker.as_mut() {
        picker.visible = false;
    }
    if app.phase != Phase::Running {
        app.stop_menu = None;
    }
    if let Some(menu) = app.stop_menu.as_mut() {
        menu.visible = false;
    }
    app.permissions.retain(|p| !p.is_closed());
    app.questions.retain(|q| !q.is_closed());
    app.record_pending_question();
    if let Some(question) = app.questions.front_mut() {
        question.visible = false;
    }
    app.sync_slash();
    let theme = Theme::current();
    frame.render_widget(
        Block::default().style(theme.primary().bg(theme.bg_base)),
        area,
    );
    if area.width < 24 || area.height < 8 {
        frame.render_widget(Paragraph::new("Window too small\nCtrl+D to quit"), area);
        return;
    }
    let compact = area.height <= 20 || area.width < 60;
    let prompt_width = area.width.saturating_sub(if compact { 2 } else { 4 });
    let answering = app.permissions.is_empty() && app.question_open();
    let input_height = app.editor.desired_height(prompt::text_width(prompt_width));
    let layout = AgentViewLayout::compute(area, input_height);
    let approval = (!app.permissions.is_empty()).then(|| permission_layout(app, &layout));
    let question_card = (!app.questions.is_empty()).then(|| crate::question::layout(app, &layout));
    // Keep the question readable above its card, including while the card is hidden.
    app.transcript_padding = question_card.as_ref().map_or(0, |card| {
        layout
            .scrollback
            .bottom()
            .saturating_sub(card.area.y)
            .min(layout.scrollback.height.saturating_sub(2)) as usize
    });
    let connection = match app.phase {
        Phase::Connecting => "Connecting",
        Phase::Disconnected => "Disconnected",
        _ => "Connected",
    };
    let workspace = clean(&app.workspace).replace('\n', " ");
    frame.render_widget(
        StatusBar {
            left: &workspace,
            center: "",
            right: connection,
        },
        layout.status_bar,
    );
    draw_transcript(frame, app, layout.scrollback);

    let running = app
        .entries
        .iter()
        .filter(|e| matches!(e, Entry::Tool(t) if t.status == ToolCallStatus::InProgress))
        .count();
    let pending = app
        .entries
        .iter()
        .filter(|e| matches!(e, Entry::Tool(t) if t.status == ToolCallStatus::Pending))
        .count();
    // An open offer to send now takes the next Enter ahead of the approval.
    let offered = !app.permissions.is_empty() && app.promote.is_some();
    let elapsed_ms = if app.compacting() {
        app.compaction_started
            .map_or(0, |s| s.elapsed().as_millis())
    } else {
        app.started.map_or(0, |s| s.elapsed().as_millis())
    };
    let activity = if app.compacting() {
        app.compaction_activity(layout.turn_status.width)
    } else if offered {
        "Enter sends the queued message · approval waits".to_string()
    } else if !app.permissions.is_empty() {
        format!("Awaiting approval · {} pending", app.permissions.len())
    } else if !answering && !app.questions.is_empty() {
        if app.questions.len() == 1 {
            "Question · /answer".into()
        } else {
            format!("{} questions · /answer", app.questions.len())
        }
    } else if !answering && app.busy() && running + pending > 0 {
        format!("{} · {running} running · {pending} waiting", app.hint)
    } else {
        app.hint.clone()
    };
    let label = if app.unread && !app.compacting() {
        format!("New messages [Ctrl+End] · {activity}")
    } else {
        activity
    };
    frame.render_widget(
        TurnStatus {
            label: &label,
            active: (app.busy() || app.phase == Phase::Connecting)
                && app.permissions.is_empty()
                && !answering,
            elapsed_ms,
        },
        layout.turn_status,
    );

    if !answering
        && !app.questions.is_empty()
        && app.permissions.is_empty()
        && app.login.is_none()
        && app.picker.is_none()
        && app.dialog.is_none()
        && app.history_picker.is_none()
        && app.stop_menu.is_none()
    {
        app.question_pending_area = layout.turn_status;
    }

    let model = clean(&app.model).replace('\n', " ");
    let cursor = Prompt {
        editor: &app.editor,
        focused: !answering
            && !app.transcript_focus
            && app.permissions.is_empty()
            && app.dialog.is_none()
            && app.login.is_none()
            && app.stop_menu.is_none()
            && app.picker.is_none()
            && app.history_picker.is_none(),
        caption: if offered {
            "Enter sends the queued message"
        } else if approval.is_some() {
            "Draft kept · approval first"
        } else if app.compacting() {
            "Draft kept"
        } else if app.busy() {
            "Enter queues · again sends now"
        } else if app.phase != Phase::Ready {
            "Draft · cannot send yet"
        } else {
            ""
        },
        model: &model,
    }
    .render(layout.prompt, frame.buffer_mut(), &mut app.editor_state);
    if let Some(cursor) = cursor {
        frame.set_cursor_position(cursor);
    }
    if !answering
        && app.permissions.is_empty()
        && app.dialog.is_none()
        && app.login.is_none()
        && app.stop_menu.is_none()
        && app.picker.is_none()
        && app.history_picker.is_none()
        && !app.slash.open
    {
        app.draft_needs_paint = false;
    }
    let usage = &app.context_usage;
    let size = if usage.size == 0 {
        "—".to_string()
    } else {
        tokens_k(usage.size)
    };
    let percent = if usage.size == 0 {
        0
    } else {
        u128::from(usage.used) * 100 / u128::from(usage.size)
    };
    let context = format!("{} / {size} ({percent}%)", tokens_k(usage.used));
    let footer = app
        .setting("permissions")
        .map(|setting| setting.current.as_str())
        .filter(|mode| matches!(*mode, "ask_user" | "full_accept" | "read_only"))
        .map(|mode| format!("{mode}  {context}"))
        .filter(|footer| footer.width() <= layout.shortcuts.width.saturating_sub(3) as usize)
        .unwrap_or(context);
    frame.render_widget(
        StatusBar {
            left: "",
            center: "",
            right: &footer,
        },
        layout.shortcuts,
    );
    if app.login.is_some() || app.picker.is_some() || app.dialog.is_some() {
        frame.buffer_mut().set_style(area, theme.muted());
    }
    if let Some(approval) = approval {
        draw_permission(frame, app, approval);
    } else if let Some(card) = question_card.filter(|_| answering) {
        crate::question::draw(frame, app, card);
    } else if app.history_picker.is_some() {
        crate::history::draw(frame, app, &layout);
    } else if app.picker.is_some() {
        draw_settings(frame, app, &layout);
    } else if app.dialog.is_some() {
        draw_dialog(frame, app, &layout);
    } else if app.slash.open {
        let items: Vec<_> = app
            .slash
            .matches
            .iter()
            .map(|item| (format!("/{}", item.name), &item.description))
            .collect();
        let rows: Vec<_> = items
            .iter()
            .map(|(label, description)| panels::MenuItem { label, description })
            .collect();
        let height = panels::menu_height(&rows, layout.prompt.width.saturating_sub(2))
            .min(layout.prompt.y.saturating_sub(layout.status_bar.bottom()));
        let menu = Rect::new(
            layout.prompt.x + 1,
            layout.prompt.y.saturating_sub(height),
            layout.prompt.width.saturating_sub(2),
            height,
        );
        let backing = Rect::new(layout.prompt.x, menu.y, layout.prompt.width, height);
        app.popups.push(Region {
            kind: Kind::Slash,
            area: backing,
            content: menu,
        });
        frame.render_widget(Clear, backing);
        frame.render_widget(
            Block::default().style(theme.primary().bg(theme.bg_base)),
            backing,
        );
        panels::menu(frame.buffer_mut(), menu, &rows, app.slash.selected);
    }
    if app.stop_menu.is_some() {
        draw_stop_menu(frame, app, &layout);
        if let Some(question) = app.questions.front_mut() {
            question.visible = false;
        }
    }
    if app.login.is_some() {
        crate::login::draw(frame, app, &layout);
    }
}

/// Drawn over whatever is open: it answers the Ctrl+C that was just pressed.
fn draw_stop_menu(frame: &mut Frame<'_>, app: &mut App, layout: &AgentViewLayout) {
    let menu = app.stop_menu.as_mut().expect("stop menu");
    let labels = ["Cancel task".to_string(), "Run in background".to_string()];
    let width = 44.min(crate::popup::width(layout));
    let rows = panels::permission_options_height(&labels, width.saturating_sub(4));
    let area = crate::popup::above_prompt(layout, width, rows.saturating_add(4));
    let body = panels::panel(frame.buffer_mut(), area, "Task is running");
    if body.is_empty() {
        return;
    }
    let options = Rect {
        height: body.height.saturating_sub(2),
        ..body
    };
    app.popups.push(Region {
        kind: Kind::Stop,
        area,
        content: options,
    });
    panels::permission_options(frame.buffer_mut(), options, &labels, menu.selected);
    menu.visible = options.height >= rows;
    frame.buffer_mut().set_line(
        body.x,
        body.bottom() - 1,
        &Line::styled(
            if menu.visible {
                "↑↓ pick · Enter confirm · Esc close"
            } else {
                "Window too small to confirm"
            },
            Theme::current().muted(),
        ),
        body.width,
    );
}

fn tokens_k(tokens: u64) -> String {
    let value = format!("{:.1}", tokens as f64 / 1024.0);
    format!("{}K", value.trim_end_matches(".0"))
}

fn draw_settings(frame: &mut Frame<'_>, app: &mut App, layout: &AgentViewLayout) {
    let picker = app.picker.as_ref().expect("picker");
    let Some(setting) = app.setting(&picker.id) else {
        return;
    };
    let theme = Theme::current();
    let searchable = setting.id == "model";
    let heartbeat = setting.id == "heartbeat";
    let matches = picker.matches(setting);
    let selected = picker.selected.min(matches.len().saturating_sub(1));
    let panel_width = if searchable {
        // Keep the width stable while filtering the catalog.
        (setting
            .choices
            .iter()
            .map(|choice| {
                choice.name.width()
                    + choice.description.width()
                    + if choice.description.is_empty() { 9 } else { 12 }
            })
            .max()
            .unwrap_or(44)
            .clamp(44, 76) as u16)
            .min(crate::popup::width(layout))
    } else {
        44.min(crate::popup::width(layout))
    };
    let width = panel_width.saturating_sub(4);
    let mut rows = Vec::new();
    let mut selected_rows = 0..0;
    for (index, source) in matches.iter().enumerate() {
        let choice = &setting.choices[*source];
        let active = index == selected;
        let style = if active {
            theme.primary().bg(theme.bg_light)
        } else {
            theme.muted()
        };
        let name = if heartbeat {
            choice.value.to_uppercase()
        } else if searchable {
            choice.name.clone()
        } else {
            choice.value.clone()
        };
        let label = format!(
            "{}{}{}{}",
            if choice.value == setting.current {
                "✓ "
            } else {
                "  "
            },
            name,
            if choice.description.is_empty() {
                ""
            } else {
                " — "
            },
            choice.description,
        );
        let start = rows.len();
        for (line_index, mut line) in
            text::plain(&label, width.saturating_sub(3).max(1) as usize, style)
                .into_iter()
                .enumerate()
        {
            line.spans.insert(
                0,
                Span::styled(
                    if active && line_index == 0 {
                        "› "
                    } else {
                        "  "
                    },
                    style,
                ),
            );
            line.style = style;
            rows.push(line);
        }
        if active {
            selected_rows = start..rows.len();
        }
    }
    let search_rows = u16::from(searchable);
    let footer_rows = 1;
    let desired_rows = rows
        .len()
        .clamp(1, 8)
        .max(selected_rows.len())
        .min(u16::MAX as usize) as u16;
    let height = desired_rows.saturating_add(search_rows + footer_rows + 2);
    let area = crate::popup::above_prompt(layout, panel_width, height);
    let body = panels::panel(
        frame.buffer_mut(),
        area,
        if searchable {
            "Select model"
        } else if heartbeat {
            "Heartbeat"
        } else {
            "Permissions"
        },
    );
    if body.is_empty() {
        return;
    }
    if searchable {
        let mut query = picker.query.clone();
        let query_width = body.width.saturating_sub(8) as usize;
        let cropped = query.width() > query_width;
        while query.width() > query_width.saturating_sub(usize::from(cropped)) {
            query.remove(0);
        }
        let search = format!("Search: {}{query}", if cropped { "…" } else { "" });
        frame.render_widget(
            Paragraph::new(search.as_str()).style(theme.primary().bg(theme.bg_light)),
            Rect::new(body.x, body.y, body.width, 1),
        );
        if body.width > 8 {
            frame.set_cursor_position((
                body.x + (search.width() as u16).min(body.width - 1),
                body.y,
            ));
        }
    }
    let choices_area = Rect::new(
        body.x,
        body.y.saturating_add(search_rows),
        body.width,
        body.height.saturating_sub(search_rows + footer_rows),
    );
    app.popups.push(Region {
        kind: Kind::Settings,
        area,
        content: choices_area,
    });
    let height = choices_area.height as usize;
    let mut scroll = selected_rows
        .start
        .saturating_sub(height / 3)
        .min(rows.len().saturating_sub(height));
    if selected_rows.end > scroll + height {
        scroll = if selected_rows.len() <= height {
            selected_rows.end.saturating_sub(height)
        } else {
            selected_rows.start
        };
    }
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("No matching models").style(theme.muted()),
            choices_area,
        );
    } else {
        for (row, line) in rows.iter().skip(scroll).take(height).enumerate() {
            let area = Rect::new(choices_area.x, choices_area.y + row as u16, width, 1);
            frame.buffer_mut().set_style(area, line.style);
            frame.buffer_mut().set_line(area.x, area.y, line, width);
        }
        if rows.len() > height {
            panels::scrollbar(frame.buffer_mut(), choices_area, rows.len(), scroll);
        }
    }
    let visible = !matches.is_empty() && height > 0 && selected_rows.len() <= height;
    let (full, compact) = if heartbeat && app.heartbeat_pending {
        ("Reading state… · Esc closes", "Loading… · Esc")
    } else if matches.is_empty() {
        ("Type to search · Esc clears", "Type · Esc clear")
    } else if !visible {
        ("Enlarge window to confirm · Esc back", "Enlarge · Esc")
    } else if !heartbeat && app.phase != Phase::Ready {
        ("Locked during a turn · Esc closes", "Locked · Esc")
    } else if !picker.query.is_empty() {
        (
            "↑↓ select · Enter confirm · Esc clears",
            "↑↓ Enter Esc clear",
        )
    } else {
        ("↑↓ select · Enter confirm · Esc closes", "↑↓ Enter Esc")
    };
    crate::popup::footer(frame.buffer_mut(), body, full, compact);
    let visible = visible && !(heartbeat && app.heartbeat_pending);
    app.picker.as_mut().expect("picker").visible = visible;
}

struct PermissionLayout {
    area: Rect,
    title_rows: u16,
    detail_rows: u16,
    option_rows: u16,
}

fn permission_layout(app: &mut App, layout: &AgentViewLayout) -> PermissionLayout {
    let permission = app.permissions.front_mut().expect("permission queue");
    let content_width = permission
        .title
        .lines()
        .map(UnicodeWidthStr::width)
        .chain(
            permission
                .labels
                .iter()
                .flat_map(|label| label.lines())
                .map(|label| label.width() + 5),
        )
        .max()
        .unwrap_or(0);
    let panel_width = if permission.expanded {
        crate::popup::width(layout)
    } else {
        (content_width + 4)
            .clamp(44, 76)
            .min(crate::popup::width(layout) as usize) as u16
    };
    let bounds = crate::popup::above_prompt(layout, panel_width, u16::MAX);
    let max_height = bounds.height;
    let width = panel_width.saturating_sub(4) as usize;
    permission.prepare(width);
    let title_rows = text::plain(&permission.title, width, Theme::current().primary())
        .len()
        .clamp(1, 2) as u16;
    let option_rows = panels::permission_options_height(&permission.labels, width as u16)
        .min(if permission.expanded { 4 } else { 6 })
        .min(max_height.saturating_sub(title_rows + 4))
        .max(1);
    let detail_rows = if permission.expanded {
        (permission.rendered.len().min(u16::MAX as usize) as u16)
            .min(max_height.saturating_sub(title_rows + option_rows + 3))
    } else {
        1
    };
    let height = (title_rows + detail_rows + option_rows + 3).min(max_height);
    let panel = Rect::new(
        bounds.x,
        bounds.bottom().saturating_sub(height),
        panel_width,
        height,
    );
    PermissionLayout {
        area: panel,
        title_rows,
        detail_rows,
        option_rows,
    }
}

fn draw_permission(frame: &mut Frame<'_>, app: &mut App, layout: PermissionLayout) {
    let theme = Theme::current();
    let area = layout.area;
    app.popups.push(Region {
        kind: Kind::Approval,
        area,
        content: Rect::default(),
    });
    if frame.area().width < 32 || frame.area().height < 10 {
        let body = panels::panel(frame.buffer_mut(), area, "Window too small");
        frame.render_widget(
            Paragraph::new("At least 32 × 10\nDraft kept, Esc cancels").style(theme.muted()),
            body,
        );
        return;
    }
    let count = app.permissions.len();
    let permission = app.permissions.front_mut().expect("permission queue");
    let prefix = if permission.demo {
        "Approval demo"
    } else {
        "Approval"
    };
    let title = if app.promote.is_some() {
        "Enter sends the queued message".to_string()
    } else {
        format!("{prefix} · {count} pending")
    };
    let body = panels::panel(frame.buffer_mut(), area, &title);
    let title_lines = text::plain(&permission.title, body.width as usize, theme.primary());
    frame.render_widget(
        Paragraph::new(title_lines),
        Rect::new(body.x, body.y, body.width, layout.title_rows),
    );
    let detail_area = Rect::new(
        body.x,
        body.y + layout.title_rows,
        body.width,
        layout.detail_rows,
    );
    app.popups.last_mut().expect("approval region").content = detail_area;
    permission.detail_height = layout.detail_rows as usize;
    if permission.expanded {
        permission.scroll = permission.scroll.min(
            permission
                .rendered
                .len()
                .saturating_sub(layout.detail_rows as usize),
        );
        let visible: Vec<_> = permission
            .rendered
            .iter()
            .skip(permission.scroll)
            .take(layout.detail_rows as usize)
            .cloned()
            .collect();
        for (row, line) in visible.iter().enumerate() {
            if line.style.bg.is_some() {
                frame.buffer_mut().set_style(
                    Rect::new(
                        detail_area.x,
                        detail_area.y + row as u16,
                        detail_area.width,
                        1,
                    ),
                    line.style,
                );
            }
        }
        frame.render_widget(Paragraph::new(visible), detail_area);
        if permission.rendered.len() > layout.detail_rows as usize {
            panels::scrollbar(
                frame.buffer_mut(),
                detail_area,
                permission.rendered.len(),
                permission.scroll,
            );
        }
    } else {
        let summary = permission
            .rendered
            .first()
            .map(ToString::to_string)
            .unwrap_or_default();
        let summary = text::truncate(&summary, body.width.saturating_sub(12) as usize);
        frame.render_widget(
            Paragraph::new(format!("▸ {summary}  Tab more")).style(theme.muted()),
            detail_area,
        );
    }
    let options_area = Rect::new(
        body.x,
        detail_area.bottom() + 1,
        body.width,
        layout.option_rows,
    );
    panels::permission_options(
        frame.buffer_mut(),
        options_area,
        &permission.labels,
        permission.selected,
    );
    app.approval_visible = !options_area.is_empty();
}

fn draw_dialog(frame: &mut Frame<'_>, app: &mut App, layout: &AgentViewLayout) {
    let theme = Theme::current();
    let dialog = app.dialog.as_mut().expect("dialog");
    let lines = text::plain(
        &clean(&dialog.text),
        crate::popup::width(layout).saturating_sub(4) as usize,
        theme.primary(),
    );
    let area = crate::popup::above_prompt(
        layout,
        crate::popup::width(layout),
        lines.len().saturating_add(4).min(u16::MAX as usize) as u16,
    );
    let body = panels::panel(frame.buffer_mut(), area, &dialog.title);
    crate::popup::footer(
        frame.buffer_mut(),
        body,
        if dialog.title == "Heartbeat" {
            "Enter state · ↑↓ scroll · Esc close"
        } else {
            "↑↓ / PgUp/Dn scroll · Esc close"
        },
        if dialog.title == "Heartbeat" {
            "Enter state · Esc"
        } else {
            "↑↓ scroll · Esc"
        },
    );
    let body = Rect {
        height: body.height.saturating_sub(1),
        ..body
    };
    app.popups.push(Region {
        kind: Kind::Dialog,
        area,
        content: body,
    });
    dialog.scroll = dialog
        .scroll
        .min(lines.len().saturating_sub(body.height as usize));
    frame.render_widget(
        Paragraph::new(
            lines
                .iter()
                .skip(dialog.scroll)
                .take(body.height as usize)
                .cloned()
                .collect::<Vec<_>>(),
        ),
        body,
    );
    if lines.len() > body.height as usize {
        panels::scrollbar(frame.buffer_mut(), body, lines.len(), dialog.scroll);
    }
}

fn draw_transcript(frame: &mut Frame<'_>, app: &mut App, area: ratatui::layout::Rect) {
    let theme = Theme::current();
    app.transcript_area = area;
    app.viewport_height = area.height as usize;
    if area.is_empty() {
        return;
    }
    if app.entries.is_empty() && app.queued.is_empty() {
        draw_welcome(frame, app, area);
        return;
    }
    // Match the left marker gutter with right padding, including the scrollbar.
    let width = area.width.saturating_sub(PREFIX) as usize;
    if app.rendered_revision != app.revision || app.rendered_width != width {
        let first = if app.rendered_width == width {
            app.dirty_from.min(app.row_ranges.len())
        } else {
            // Rows wrap anew, so the selected cells no longer hold the same text.
            app.selection = None;
            0
        };
        let start = if first == 0 {
            0
        } else {
            app.row_ranges[first - 1].end
        };
        // A selection stays on its text when an entry above it changes height.
        let hold = |row: usize| {
            let entry = app.rendered_meta.get(row)?.entry;
            Some((entry, row - app.row_ranges.get(entry)?.start))
        };
        let held = app
            .selection
            .as_ref()
            .map(|selection| [hold(selection.anchor.0), hold(selection.head.0)]);
        app.rendered.truncate(start);
        app.rendered_meta.truncate(start);
        app.row_ranges.truncate(first);
        for (index, entry) in app.entries.iter().enumerate().skip(first) {
            let start = app.rendered.len();
            push_entry(
                &mut app.rendered,
                &mut app.rendered_meta,
                entry,
                index,
                width,
            );
            app.row_ranges.push(start..app.rendered.len());
        }
        for (index, message) in app.queued.iter().enumerate() {
            push_entry(
                &mut app.rendered,
                &mut app.rendered_meta,
                &Entry::User(message.text.clone()),
                app.entries.len() + index,
                width,
            );
        }
        if let (Some(selection), Some(held)) = (app.selection.as_mut(), held) {
            for (point, held) in [&mut selection.anchor, &mut selection.head]
                .into_iter()
                .zip(held)
            {
                if let Some((entry, offset)) = held {
                    point.0 = app.row_ranges[entry].start + offset;
                }
            }
        }
        app.rendered_revision = app.revision;
        app.rendered_width = width;
        app.dirty_from = app.entries.len();
    }
    let content_height = app.rendered.len().saturating_add(app.transcript_padding);
    let max = content_height.saturating_sub(app.viewport_height);
    app.scroll = if app.follow { max } else { app.scroll.min(max) };
    if app.reveal_selection {
        if let Some(range) = app.row_ranges.get(app.selected) {
            if range.start < app.scroll || range.start >= app.scroll + app.viewport_height {
                app.scroll = range.start.min(max);
            }
        }
        app.reveal_selection = false;
    }
    let selected = app
        .transcript_focus
        .then(|| app.row_ranges.get(app.selected))
        .flatten();
    let visible: Vec<_> = app
        .rendered
        .iter()
        .enumerate()
        .skip(app.scroll)
        .take(app.viewport_height)
        .map(|(i, line)| {
            let mut line = line.clone();
            if selected.is_some_and(|range| range.contains(&i) && i + 1 < range.end) {
                line.style = line.style.bg(theme.bg_visual);
                for span in &mut line.spans {
                    span.style = span.style.bg(theme.bg_visual);
                }
            }
            line
        })
        .collect();
    for (row, line) in visible.iter().enumerate() {
        if line.style.bg.is_some() {
            let entry = app.rendered_meta[app.scroll + row].entry;
            let full_width = line.style.bg == Some(theme.bg_visual)
                || entry >= app.entries.len()
                || matches!(app.entries[entry], Entry::User(_));
            let (left, background_width) = if full_width {
                (0, area.width.saturating_sub(1))
            } else {
                (PREFIX, (width as u16).saturating_sub(PREFIX))
            };
            frame.buffer_mut().set_style(
                Rect::new(area.x + left, area.y + row as u16, background_width, 1),
                line.style,
            );
        }
    }
    frame.render_widget(Paragraph::new(visible), area);
    if let Some((start, end)) = app.selection_span() {
        let last = end
            .0
            .min((app.scroll + app.viewport_height).min(app.rendered.len()) - 1);
        for row in start.0.max(app.scroll)..=last {
            if !app.rendered_meta[row].text {
                continue;
            }
            let from = if row == start.0 { start.1 } else { 0 };
            let to = if row == end.0 { end.1 } else { u16::MAX };
            let covered = cells(&app.rendered[row], from.max(PREFIX), to).1;
            frame.buffer_mut().set_style(
                Rect::new(
                    area.x + covered.start,
                    area.y + (row - app.scroll) as u16,
                    covered.len() as u16,
                    1,
                ),
                Style::new().bg(theme.bg_visual),
            );
        }
    }
    if max > 0 {
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(theme.fg(theme.scrollbar_bg))
            .thumb_style(theme.fg(theme.gray_dim));
        frame.render_stateful_widget(
            scrollbar,
            area,
            &mut ScrollbarState::new(content_height)
                .position(app.scroll)
                .viewport_content_length(app.viewport_height),
        );
    }
}

fn draw_welcome(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let theme = Theme::current();
    let ready = app.phase == Phase::Ready;
    let start = if app.phase == Phase::Setup {
        "/login  connect a model provider"
    } else if ready {
        "Enter a task to start"
    } else {
        "You can draft below"
    };
    let title = format!("MindCode {}", env!("CARGO_PKG_VERSION"));
    let lines = if area.height < 6 {
        vec![
            Line::styled(title, theme.primary()),
            Line::styled(start, theme.muted()),
        ]
    } else {
        let mut lines = vec![
            Line::styled("╭─╮╭─╮", theme.primary()),
            Line::styled(format!("│ ╰╯ │  {title}"), theme.primary()),
            Line::styled("╵    ╵", theme.primary()),
            Line::default(),
        ];
        if area.height >= 10 {
            lines.push(Line::styled(
                text::truncate(&clean(&app.workspace).replace('\n', " "), 36),
                theme.muted(),
            ));
            lines.push(Line::default());
        }
        lines.push(Line::styled(start, theme.primary()));
        lines.push(Line::styled("/help   commands, keys", theme.muted()));
        lines.push(Line::styled("/status this session", theme.muted()));
        lines
    };
    let width = 36.min(area.width);
    let height = (lines.len() as u16).min(area.height);
    let welcome = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    frame.render_widget(Paragraph::new(lines), welcome);
}

/// Appends the rows of an entry and the blank row after it.
fn push_entry(
    lines: &mut Vec<Line<'static>>,
    meta: &mut Vec<RowMeta>,
    entry: &Entry,
    entry_index: usize,
    width: usize,
) {
    let theme = Theme::current();
    let body_width = width.saturating_sub(PREFIX as usize).max(1);
    let (rows, first, rest, accent) = match entry {
        Entry::User(body) => (
            text::plain_rows(&clean(body), body_width, theme.primary())
                .into_iter()
                .map(crate::diff::RenderedRow::from)
                .collect(),
            "  › ",
            "    ",
            theme.accent_user,
        ),
        Entry::Assistant(body) => (
            text::markdown_rows(&clean(body), body_width)
                .into_iter()
                .map(crate::diff::RenderedRow::from)
                .collect(),
            "    ",
            "    ",
            theme.accent_assistant,
        ),
        Entry::Notice(body) => (
            text::plain_rows(&clean(body), body_width, theme.fg(theme.warning))
                .into_iter()
                .map(crate::diff::RenderedRow::from)
                .collect(),
            "  ! ",
            "    ",
            theme.warning,
        ),
        Entry::Compaction(status) => {
            let cancelled = status.state == crate::compaction::State::Cancelled;
            let title = match (cancelled, body_width < 48) {
                (true, true) => "Cancelled",
                (true, false) => "Compaction cancelled",
                (false, true) => "Compacted",
                (false, false) => "Context compacted",
            };
            let mut parts = vec![title.to_string()];
            if cancelled {
                parts.push("Context kept".into());
            } else if let Some(after) = status.after {
                parts.push(format!(
                    "{}{} → {}",
                    if status.estimated { "~" } else { "" },
                    tokens_k(status.before),
                    tokens_k(after),
                ));
            }
            if let Some(elapsed) = status.elapsed_ms {
                parts.push(format!("{:.1}s", elapsed as f64 / 1000.0));
            }
            let mut label = String::new();
            let mut used = 0;
            for part in parts {
                if !label.is_empty() {
                    if used + 3 + part.width() <= body_width {
                        label.push_str(" · ");
                        used += 3;
                    } else {
                        label.push('\n');
                        used = 0;
                    }
                }
                used += part.width();
                label.push_str(&part);
            }
            if !label.contains('\n') && label.width() + 3 <= body_width {
                label.push(' ');
                label.push_str(&"─".repeat(body_width - label.width()));
            }
            (
                text::plain_rows(&label, body_width, theme.muted())
                    .into_iter()
                    .map(crate::diff::RenderedRow::from)
                    .collect(),
                "  ─ ",
                "    ",
                theme.gray,
            )
        }
        Entry::Tool(tool) => {
            let accent = match tool.status {
                ToolCallStatus::InProgress => theme.md_code,
                ToolCallStatus::Failed => theme.accent_error,
                ToolCallStatus::Completed => theme.gray_bright,
                _ => theme.accent_tool,
            };
            (
                tool_rows(tool, body_width),
                if tool.expanded { "  ▾ " } else { "  ▸ " },
                "    ",
                accent,
            )
        }
    };
    let blank = RowMeta {
        entry: entry_index,
        ..RowMeta::default()
    };
    let user = matches!(entry, Entry::User(_));
    if user {
        lines.push(Line::styled("", theme.primary().bg(theme.bg_light)));
        meta.push(blank);
    }
    for (index, row) in rows.into_iter().enumerate() {
        let copy_padding = row.copy_padding;
        let row = row.text;
        let mut line = row.line;
        line.spans.insert(
            0,
            Span::styled(
                if index == 0 { first } else { rest },
                theme.fg(accent).bg(theme.bg_base),
            ),
        );
        if user {
            line.style = line.style.bg(theme.bg_light);
            for span in &mut line.spans {
                span.style = span.style.bg(theme.bg_light);
            }
        }
        lines.push(line);
        meta.push(RowMeta {
            entry: entry_index,
            text: true,
            continued: row.continued,
            copy_padding,
            source: matches!(entry, Entry::Assistant(_)).then_some(row.source),
        });
    }
    if user {
        lines.push(Line::styled("", theme.primary().bg(theme.bg_light)));
        meta.push(blank);
    }
    lines.push(Line::default());
    meta.push(blank);
}

/// A row that is a line of its own.
fn row(line: Line<'static>) -> crate::diff::RenderedRow {
    text::Row {
        line,
        source: 0,
        continued: false,
    }
    .into()
}

fn tool_rows(tool: &ToolEntry, width: usize) -> Vec<crate::diff::RenderedRow> {
    let theme = Theme::current();
    let (name, subject) = tool.title.split_once(' ').unwrap_or((&tool.title, ""));
    let label = match name {
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "command" => "Run",
        other => other,
    };
    let status = match tool.status {
        _ if tool.skipped => "Skipped",
        ToolCallStatus::Pending => "Waiting",
        ToolCallStatus::InProgress => "Running",
        ToolCallStatus::Completed => "Done",
        ToolCallStatus::Failed => "Failed",
        _ => "Unknown",
    };
    let elapsed = tool
        .elapsed_ms
        .map(|ms| format!(" · {ms}ms"))
        .unwrap_or_default();
    let label = text::truncate(label, width.saturating_sub(status.width() + 3));
    let tail = text::truncate(
        &format!("  {status}{elapsed}"),
        width.saturating_sub(label.width() + 1),
    );
    let detail_width = width.saturating_sub(label.width() + 1 + tail.width());
    let detail = text::truncate(&subject.replace('\n', " "), detail_width);
    let mut lines = vec![row(Line::from(vec![
        Span::styled(format!("{label} "), theme.muted()),
        Span::styled(detail.clone(), theme.fg(theme.text_secondary)),
        Span::styled(tail, theme.muted()),
    ]))];
    if !tool.expanded {
        return lines;
    }
    let qualifier = if tool.skipped {
        "Not applied"
    } else {
        match tool.status {
            ToolCallStatus::Completed => "",
            ToolCallStatus::Failed => "Unconfirmed",
            _ => "Proposed",
        }
    };
    if !tool.content_diffs.is_empty() {
        for diff in &tool.content_diffs {
            append_diff(
                &mut lines,
                diff,
                qualifier,
                tool.content_diffs.len() > 1 || !detail.contains(&diff.path),
                width,
            );
        }
    } else if let Some(diff) = &tool.input_diff {
        append_diff(
            &mut lines,
            diff,
            qualifier,
            !detail.contains(&diff.path),
            width,
        );
    } else if !tool.input.is_empty() {
        lines.push(row(Line::styled("Input", theme.muted())));
        lines.extend(
            text::plain_rows(&tool.input, width, theme.muted())
                .into_iter()
                .map(crate::diff::RenderedRow::from),
        );
    }
    if !tool.output.is_empty() {
        lines.push(row(Line::styled("Output", theme.muted())));
        let style = if tool.status == ToolCallStatus::Failed {
            theme.fg(theme.accent_error)
        } else {
            theme.primary().bg(theme.bg_dark)
        };
        lines.extend(
            text::plain_rows(&tool.output, width, style)
                .into_iter()
                .map(crate::diff::RenderedRow::from),
        );
    }
    lines
}

fn append_diff(
    lines: &mut Vec<crate::diff::RenderedRow>,
    diff: &DiffPreview,
    qualifier: &str,
    show_path: bool,
    width: usize,
) {
    lines.extend(crate::diff::rows_with_copy(
        diff, qualifier, show_path, width,
    ));
}

#[cfg(test)]
pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
    crate::presentation::text::plain(text, width, ratatui::style::Style::default())
        .into_iter()
        .map(|row| row.spans.iter().map(|span| span.content.as_ref()).collect())
        .collect()
}
