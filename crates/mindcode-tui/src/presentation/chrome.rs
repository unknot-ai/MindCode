use super::{text, theme::Theme};
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Margin, Rect},
    text::{Line, Span},
    widgets::Widget,
};
use unicode_width::UnicodeWidthStr;

pub(crate) struct AgentViewLayout {
    pub status_bar: Rect,
    pub scrollback: Rect,
    pub turn_status: Rect,
    pub prompt: Rect,
    pub shortcuts: Rect,
}

impl AgentViewLayout {
    pub fn compute(area: Rect, input_height: u16) -> Self {
        let spacious = area.width >= 60 && area.height > 20;
        let gap = u16::from(spacious);
        let content = area.inner(Margin::new(1 + gap, gap));
        let input_rows = input_height
            .max(1)
            .min((content.height / 2).saturating_sub(2).clamp(1, 6));
        let rows = Layout::vertical([
            Constraint::Length(1 + gap),
            Constraint::Min(2),
            Constraint::Length(gap),
            Constraint::Length(1),
            Constraint::Length(input_rows + 2),
            Constraint::Length(1),
        ])
        .split(content);
        Self {
            status_bar: Rect {
                height: rows[0].height.min(1),
                ..rows[0]
            },
            scrollback: rows[1],
            turn_status: rows[3],
            prompt: rows[4],
            shortcuts: rows[5],
        }
    }
}

pub(crate) struct StatusBar<'a> {
    pub left: &'a str,
    pub center: &'a str,
    pub right: &'a str,
}

impl Widget for StatusBar<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        let style = Theme::current().muted();
        let right = text::truncate(self.right, area.width.saturating_sub(3).into());
        let right_start = area.right() - right.width() as u16;
        let left = text::truncate(self.left, right_start.saturating_sub(area.x + 3).into());
        buf.set_stringn(area.x, area.y, &left, area.width as usize, style);
        buf.set_stringn(right_start, area.y, &right, right.width(), style);
        let middle = area.x + area.width.saturating_sub(self.center.width() as u16) / 2;
        if middle > area.x + left.width() as u16 + 2
            && middle + self.center.width() as u16 + 2 < right_start
        {
            buf.set_stringn(middle, area.y, self.center, self.center.width(), style);
        }
    }
}

pub(crate) struct TurnStatus<'a> {
    pub label: &'a str,
    pub active: bool,
    pub elapsed_ms: u128,
}

impl Widget for TurnStatus<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        let theme = Theme::current();
        let elapsed = if self.active && area.width >= 50 {
            format!("{}s", self.elapsed_ms / 1000)
        } else {
            String::new()
        };
        let available = area.width.saturating_sub(elapsed.len() as u16);
        let glyph = if self.active {
            ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"][(self.elapsed_ms / 133 % 8) as usize]
        } else {
            "·"
        };
        let line = Line::from(vec![
            Span::styled(format!("{glyph} "), theme.fg(theme.accent_assistant)),
            Span::styled(
                text::truncate(self.label, available.saturating_sub(3).into()),
                theme.muted(),
            ),
        ]);
        buf.set_line(area.x, area.y, &line, available);
        buf.set_stringn(
            area.right() - elapsed.len() as u16,
            area.y,
            &elapsed,
            elapsed.len(),
            theme.muted(),
        );
    }
}
