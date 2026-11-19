use crate::presentation::{chrome::AgentViewLayout, theme::Theme};
use ratatui::{buffer::Buffer, layout::Rect, text::Line};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Approval,
    Question,
    History,
    Settings,
    Dialog,
    Slash,
    Stop,
    Login,
}

/// Painted regions, in drawing order. Covered panels still block mouse input.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Region {
    pub kind: Kind,
    pub area: Rect,
    pub content: Rect,
}

impl crate::state::App {
    pub(crate) fn active_popup(&self) -> Option<Kind> {
        if self.login.is_some() {
            Some(Kind::Login)
        } else if self.stop_menu.is_some() && self.phase == crate::state::Phase::Running {
            Some(Kind::Stop)
        } else if self.permissions.front().is_some_and(|p| !p.is_closed()) {
            Some(Kind::Approval)
        } else if self.question_open() {
            Some(Kind::Question)
        } else if self.history_picker.is_some() {
            Some(Kind::History)
        } else if self.picker.is_some() {
            Some(Kind::Settings)
        } else if self.dialog.is_some() {
            Some(Kind::Dialog)
        } else if self.slash.open {
            Some(Kind::Slash)
        } else {
            None
        }
    }
}

pub(crate) fn width(layout: &AgentViewLayout) -> u16 {
    layout.prompt.width.min(76)
}

pub(crate) fn above_prompt(layout: &AgentViewLayout, width: u16, height: u16) -> Rect {
    let available = layout
        .shortcuts
        .y
        .saturating_sub(layout.status_bar.bottom());
    let top = layout.status_bar.bottom() + if available >= 14 { 3 } else { 1 };
    let bottom = layout.prompt.y.saturating_sub(1);
    // Short terminals still need room for an option, answer and footer.
    let bottom = if bottom.saturating_sub(top) >= 6 {
        bottom
    } else {
        layout.shortcuts.y
    };
    let height = height.min(bottom.saturating_sub(top));
    Rect::new(
        layout.prompt.x,
        bottom.saturating_sub(height),
        width.min(layout.prompt.width),
        height,
    )
}

pub(crate) fn footer(buf: &mut Buffer, body: Rect, full: &str, compact: &str) {
    if body.is_empty() {
        return;
    }
    let hint = if full.width() <= body.width as usize {
        full
    } else {
        compact
    };
    buf.set_line(
        body.x,
        body.bottom() - 1,
        &Line::styled(hint, Theme::current().muted()),
        body.width,
    );
}
