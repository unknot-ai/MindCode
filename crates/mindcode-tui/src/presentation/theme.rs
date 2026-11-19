use ratatui::style::{Color, Style};

/// A neutral surface with blue accents and semantic red/green changes.
pub(crate) struct Theme {
    pub bg_base: Color,
    pub bg_light: Color,
    pub bg_dark: Color,
    pub bg_visual: Color,
    pub text_secondary: Color,
    pub gray: Color,
    pub gray_bright: Color,
    pub gray_dim: Color,
    pub accent_user: Color,
    pub accent_assistant: Color,
    pub accent_tool: Color,
    pub accent_error: Color,
    pub warning: Color,
    pub md_code: Color,
    pub md_code_bg: Color,
    pub scrollbar_bg: Color,
    pub diff_delete_bg: Color,
    pub diff_delete_fg: Color,
    pub diff_insert_bg: Color,
    pub diff_insert_fg: Color,
    pub diff_equal_fg: Color,
    pub diff_gutter_fg: Color,
}

impl Theme {
    pub fn current() -> Self {
        Self {
            bg_base: Color::Rgb(19, 22, 27),
            bg_light: Color::Rgb(30, 35, 42),
            bg_dark: Color::Rgb(24, 28, 34),
            bg_visual: Color::Rgb(49, 62, 78),
            text_secondary: Color::Rgb(191, 199, 210),
            gray: Color::Rgb(139, 149, 162),
            gray_bright: Color::Rgb(161, 172, 185),
            gray_dim: Color::Rgb(77, 88, 102),
            accent_user: Color::Rgb(214, 221, 230),
            accent_assistant: Color::Rgb(131, 181, 244),
            accent_tool: Color::Rgb(161, 172, 185),
            accent_error: Color::Rgb(244, 139, 139),
            warning: Color::Rgb(230, 193, 123),
            md_code: Color::Rgb(151, 200, 228),
            md_code_bg: Color::Rgb(24, 28, 34),
            scrollbar_bg: Color::Rgb(30, 35, 42),
            diff_delete_bg: Color::Rgb(61, 28, 33),
            diff_delete_fg: Color::Rgb(244, 139, 139),
            diff_insert_bg: Color::Rgb(24, 49, 36),
            diff_insert_fg: Color::Rgb(142, 207, 161),
            diff_equal_fg: Color::Rgb(139, 149, 162),
            diff_gutter_fg: Color::Rgb(139, 149, 162),
        }
    }

    pub fn fg(&self, color: Color) -> Style {
        Style::default().fg(color)
    }

    pub fn primary(&self) -> Style {
        self.fg(Color::Rgb(226, 232, 240))
    }

    pub fn muted(&self) -> Style {
        self.fg(self.gray)
    }
}
