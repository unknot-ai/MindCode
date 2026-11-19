use super::{text, theme::Theme};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
    widgets::{
        Block, BorderType, Clear, Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget,
        Widget,
    },
};
use unicode_width::UnicodeWidthStr;

pub(crate) struct MenuItem<'a> {
    pub label: &'a str,
    pub description: &'a str,
}

pub(crate) fn panel(buf: &mut Buffer, area: Rect, title: &str) -> Rect {
    let theme = Theme::current();
    Clear.render(area, buf);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.fg(theme.gray_dim))
        .style(theme.primary().bg(theme.bg_base))
        .title(Line::styled(
            format!(
                " {} ",
                text::truncate(title, area.width.saturating_sub(6).into())
            ),
            theme.muted(),
        ));
    let inner = block.inner(area);
    block.render(area, buf);
    Rect::new(
        inner.x.saturating_add(1),
        inner.y,
        inner.width.saturating_sub(2),
        inner.height,
    )
}

fn choices(
    options: &[String],
    selected: usize,
    width: usize,
) -> (Vec<Line<'static>>, std::ops::Range<usize>) {
    let theme = Theme::current();
    let mut result = Vec::new();
    let mut selection = 0..0;
    for (index, label) in options.iter().enumerate() {
        let start = result.len();
        let active = index == selected;
        let style = if active {
            theme.primary().bg(theme.bg_light)
        } else {
            theme.muted().bg(theme.bg_base)
        };
        let marker = if active { "›" } else { " " };
        let key = if index < 9 {
            (index + 1).to_string()
        } else {
            " ".into()
        };
        let wrapped = text::plain(label, width.saturating_sub(4).max(1), style);
        for (row, mut line) in wrapped.into_iter().enumerate() {
            line.spans.insert(
                0,
                Span::styled(
                    if row == 0 {
                        format!("{marker} {key} ")
                    } else {
                        "    ".into()
                    },
                    style,
                ),
            );
            result.push(line);
        }
        if active {
            selection = start..result.len();
        }
    }
    (result, selection)
}

fn draw_rows(
    buf: &mut Buffer,
    area: Rect,
    lines: &[Line<'static>],
    selected: std::ops::Range<usize>,
) {
    if area.is_empty() {
        return;
    }
    let height = area.height as usize;
    let mut offset = selected
        .start
        .saturating_sub(height / 3)
        .min(lines.len().saturating_sub(height));
    if selected.end > offset + height {
        offset = if selected.len() > height {
            selected.start
        } else {
            selected.end - height
        };
    }
    let width = area.width.saturating_sub(1);
    for (index, line) in lines.iter().skip(offset).take(height).enumerate() {
        let y = area.y + index as u16;
        buf.set_style(Rect::new(area.x, y, width, 1), line.style);
        buf.set_line(area.x, y, line, width);
    }
    if lines.len() > height {
        scrollbar(buf, area, lines.len(), offset);
    }
}

pub(crate) fn permission_options_height(options: &[String], width: u16) -> u16 {
    choices(options, 0, width.saturating_sub(1).into())
        .0
        .len()
        .min(u16::MAX as usize) as u16
}

pub(crate) fn permission_options(
    buf: &mut Buffer,
    area: Rect,
    options: &[String],
    selected: usize,
) {
    let (lines, selected) = choices(options, selected, area.width.saturating_sub(1).into());
    draw_rows(buf, area, &lines, selected);
}

fn commands(
    items: &[MenuItem<'_>],
    selected: usize,
    width: usize,
) -> (Vec<Line<'static>>, std::ops::Range<usize>) {
    let theme = Theme::current();
    let label_width = items
        .iter()
        .map(|item| item.label.width())
        .max()
        .unwrap_or(0)
        .min(40)
        .min(width.saturating_sub(2) * 3 / 5);
    let mut lines = Vec::new();
    let mut selection = 0..0;
    for (index, item) in items.iter().enumerate() {
        let start = lines.len();
        let active = index == selected;
        let bg = if active {
            theme.bg_visual
        } else {
            theme.bg_light
        };
        let label = text::truncate(item.label, label_width);
        for (row, mut description) in text::plain(
            item.description,
            width.saturating_sub(label_width + 4).max(1),
            theme.muted().bg(bg),
        )
        .into_iter()
        .enumerate()
        {
            let prefix = if row == 0 {
                format!(
                    "{}{}{}  ",
                    if active { "❯ " } else { "  " },
                    label,
                    " ".repeat(label_width.saturating_sub(label.width()))
                )
            } else {
                " ".repeat(label_width + 4)
            };
            description
                .spans
                .insert(0, Span::styled(prefix, theme.primary().bg(bg)));
            description.style = theme.primary().bg(bg);
            lines.push(description);
        }
        if active {
            selection = start..lines.len();
        }
    }
    (lines, selection)
}

pub(crate) fn menu_height(items: &[MenuItem<'_>], width: u16) -> u16 {
    commands(items, 0, width.saturating_sub(1).into())
        .0
        .len()
        .clamp(1, 8) as u16
}

pub(crate) fn menu(buf: &mut Buffer, area: Rect, items: &[MenuItem<'_>], selected: usize) {
    Clear.render(area, buf);
    Block::default()
        .style(Theme::current().primary().bg(Theme::current().bg_light))
        .render(area, buf);
    let (lines, selected) = commands(items, selected, area.width.saturating_sub(1).into());
    draw_rows(buf, area, &lines, selected);
}

pub(crate) fn scrollbar(buf: &mut Buffer, area: Rect, total: usize, position: usize) {
    let theme = Theme::current();
    let mut state = ScrollbarState::new(total)
        .position(position)
        .viewport_content_length(area.height.into());
    Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some("│"))
        .thumb_symbol("┃")
        .track_style(theme.fg(theme.scrollbar_bg))
        .thumb_style(theme.fg(theme.gray_dim))
        .render(area, buf, &mut state);
}
