use super::{text, theme::Theme, TextArea, TextAreaState};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::Line,
    widgets::{Block, BorderType, Widget},
};

pub(crate) fn text_width(width: u16) -> u16 {
    width.saturating_sub(6).max(1)
}

pub(crate) struct Prompt<'a> {
    pub editor: &'a TextArea,
    pub focused: bool,
    pub caption: &'a str,
    pub model: &'a str,
}

impl Prompt<'_> {
    pub fn render(
        self,
        area: Rect,
        buf: &mut Buffer,
        state: &mut TextAreaState,
    ) -> Option<(u16, u16)> {
        if area.width < 8 || area.height < 3 {
            return None;
        }
        let theme = Theme::current();
        let border = if self.focused {
            theme.gray_dim
        } else {
            theme.bg_light
        };
        let caption = text::truncate(self.caption, area.width.saturating_sub(8).into());
        let model = text::truncate(self.model, area.width.saturating_sub(6).into());
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .style(theme.primary().bg(theme.bg_base))
            .border_style(theme.fg(border));
        if !caption.is_empty() {
            block = block
                .title_top(Line::styled(format!(" {caption} "), theme.muted()).right_aligned());
        }
        if !model.is_empty() {
            block = block
                .title_bottom(Line::styled(format!(" {model} "), theme.muted()).right_aligned());
        }
        block.render(area, buf);
        let input = Rect::new(
            area.x + 4,
            area.y + 1,
            text_width(area.width),
            area.height - 2,
        );
        buf.set_string(area.x + 2, area.y + 1, "❯ ", theme.fg(theme.accent_user));
        self.editor.render(input, buf, state);
        if self.focused {
            self.editor.cursor_pos_with_state(input, *state)
        } else {
            buf.set_style(input, theme.muted());
            None
        }
    }
}
