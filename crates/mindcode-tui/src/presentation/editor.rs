use super::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect};
use std::{cell::Cell, ops::Range};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Default)]
struct Draft {
    text: String,
    cursor: usize,
    anchor: Option<usize>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct TextAreaState {
    scroll: usize,
}

pub(crate) struct TextArea {
    draft: Draft,
    undo: Vec<Draft>,
    redo: Vec<Draft>,
    width: Cell<usize>,
    preferred_column: Option<usize>,
    clipboard: String,
}

impl TextArea {
    pub fn new() -> Self {
        Self {
            draft: Draft::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            width: Cell::new(80),
            preferred_column: None,
            clipboard: String::new(),
        }
    }
    pub fn text(&self) -> &str {
        &self.draft.text
    }
    pub fn cursor(&self) -> usize {
        self.draft.cursor
    }
    pub fn set_text(&mut self, value: &str) {
        self.draft = Draft {
            text: value.replace("\r\n", "\n").replace('\r', "\n"),
            cursor: 0,
            anchor: None,
        };
        self.draft.cursor = self.draft.text.len();
        self.preferred_column = None;
    }
    pub fn set_cursor(&mut self, position: usize) {
        self.draft.cursor = self
            .text()
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .chain(std::iter::once(self.text().len()))
            .take_while(|i| *i <= position)
            .last()
            .unwrap_or(0);
        self.draft.anchor = None;
        self.preferred_column = None;
    }
    pub fn clear_history(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
    fn selection(&self) -> Range<usize> {
        let anchor = self.draft.anchor.unwrap_or(self.cursor());
        anchor.min(self.cursor())..anchor.max(self.cursor())
    }
    fn replace(&mut self, range: Range<usize>, value: &str) {
        if range.is_empty() && value.is_empty() {
            return;
        }
        self.undo.push(self.draft.clone());
        // Bound retained drafts even during long typing sessions.
        if self.undo.len() > 128 {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.draft.text.replace_range(range.clone(), value);
        let inserted_end = range.start + value.len();
        self.draft.cursor = self
            .text()
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .chain(std::iter::once(self.text().len()))
            .find(|i| *i >= inserted_end)
            .unwrap();
        self.draft.anchor = None;
        self.preferred_column = None;
    }
    pub fn insert_str(&mut self, value: &str) {
        self.replace(
            self.selection(),
            &value.replace("\r\n", "\n").replace('\r', "\n"),
        );
    }
    pub fn undo(&mut self) -> bool {
        if let Some(previous) = self.undo.pop() {
            self.redo.push(std::mem::replace(&mut self.draft, previous));
            self.preferred_column = None;
            true
        } else {
            false
        }
    }
    fn redo(&mut self) {
        if let Some(next) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.draft, next));
            self.preferred_column = None;
        }
    }
    fn previous(&self) -> usize {
        self.text()[..self.cursor()]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }
    fn next(&self) -> usize {
        self.cursor()
            + self.text()[self.cursor()..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }
    fn word(&self, forward: bool) -> usize {
        if forward {
            let tail = &self.text()[self.cursor()..];
            let mut distance = 0;
            let mut saw_word = false;
            for glyph in tail.graphemes(true) {
                if saw_word && glyph.chars().all(char::is_whitespace) {
                    break;
                }
                saw_word |= !glyph.chars().all(char::is_whitespace);
                distance += glyph.len();
            }
            self.cursor() + distance
        } else {
            let mut position = self.cursor();
            let mut saw_word = false;
            for (index, glyph) in self.text()[..self.cursor()].grapheme_indices(true).rev() {
                if saw_word && glyph.chars().all(char::is_whitespace) {
                    break;
                }
                saw_word |= !glyph.chars().all(char::is_whitespace);
                position = index;
            }
            position
        }
    }
    fn line_start(&self) -> usize {
        self.text()[..self.cursor()]
            .rfind('\n')
            .map_or(0, |i| i + 1)
    }
    fn line_end(&self) -> usize {
        self.text()[self.cursor()..]
            .find('\n')
            .map_or(self.text().len(), |i| self.cursor() + i)
    }
    fn move_to(&mut self, position: usize, select: bool) {
        self.draft.anchor = if select {
            Some(self.draft.anchor.unwrap_or(self.cursor()))
        } else {
            None
        };
        self.draft.cursor = position;
    }
    fn vertical(&mut self, down: bool, select: bool) {
        let layout = self.layout(self.width.get());
        let (row, column) = layout.cursor(self.cursor());
        let column = *self.preferred_column.get_or_insert(column);
        let target = if down {
            (row + 1).min(layout.rows.len() - 1)
        } else {
            row.saturating_sub(1)
        };
        let positions = &layout.rows[target];
        let position = positions
            .iter()
            .take_while(|(_, x)| *x <= column)
            .last()
            .unwrap()
            .0;
        self.move_to(position, select);
    }
    pub fn input(&mut self, event: KeyEvent) {
        if event.kind == KeyEventKind::Release {
            return;
        }
        let control = event.modifiers.contains(KeyModifiers::CONTROL);
        let command = event.modifiers.contains(KeyModifiers::SUPER);
        let alt = event.modifiers.contains(KeyModifiers::ALT);
        let shift = event.modifiers.contains(KeyModifiers::SHIFT);
        let word = control || alt;
        match event.code {
            KeyCode::Char('z' | 'Z') if control || command => {
                if shift {
                    self.redo();
                } else {
                    self.undo();
                }
            }
            KeyCode::Char('z') if alt => self.redo(),
            KeyCode::Char('y') if control => {
                let value = self.clipboard.clone();
                self.insert_str(&value);
            }
            KeyCode::Char('a') if command => {
                self.draft.anchor = Some(0);
                self.draft.cursor = self.text().len();
            }
            KeyCode::Up | KeyCode::Down => {
                self.vertical(event.code == KeyCode::Down, shift);
                return;
            }
            KeyCode::Char('p' | 'n') if control => {
                self.vertical(event.code == KeyCode::Char('n'), shift);
                return;
            }
            KeyCode::Left => self.move_to(
                if command {
                    self.line_start()
                } else if word {
                    self.word(false)
                } else {
                    self.previous()
                },
                shift,
            ),
            KeyCode::Right => self.move_to(
                if command {
                    self.line_end()
                } else if word {
                    self.word(true)
                } else {
                    self.next()
                },
                shift,
            ),
            KeyCode::Home => self.move_to(if control { 0 } else { self.line_start() }, shift),
            KeyCode::End => self.move_to(
                if control {
                    self.text().len()
                } else {
                    self.line_end()
                },
                shift,
            ),
            KeyCode::Char('a') if control => self.move_to(self.line_start(), shift),
            KeyCode::Char('e') if control => self.move_to(self.line_end(), shift),
            KeyCode::Char('b' | 'f') if control || alt => {
                let forward = event.code == KeyCode::Char('f');
                self.move_to(
                    if alt {
                        self.word(forward)
                    } else if forward {
                        self.next()
                    } else {
                        self.previous()
                    },
                    shift,
                );
            }
            KeyCode::Backspace | KeyCode::Delete => {
                let backward = event.code == KeyCode::Backspace;
                let range = if !self.selection().is_empty() {
                    self.selection()
                } else if backward {
                    (if command {
                        self.line_start()
                    } else if word {
                        self.word(false)
                    } else {
                        self.previous()
                    })..self.cursor()
                } else {
                    self.cursor()..if word || command {
                        self.word(true)
                    } else {
                        self.next()
                    }
                };
                self.replace(range, "");
            }
            KeyCode::Char('w' | 'u' | 'k' | 'h' | 'd') if control => {
                let range = match event.code {
                    KeyCode::Char('w') => self.word(false)..self.cursor(),
                    KeyCode::Char('u') => self.line_start()..self.cursor(),
                    KeyCode::Char('k') => {
                        self.cursor()..if self.cursor() == self.line_end() {
                            self.next()
                        } else {
                            self.line_end()
                        }
                    }
                    KeyCode::Char('h') => self.previous()..self.cursor(),
                    _ => self.cursor()..self.next(),
                };
                self.clipboard = self.text()[range.clone()].to_owned();
                self.replace(range, "");
            }
            KeyCode::Char('d') if alt => self.replace(self.cursor()..self.word(true), ""),
            KeyCode::Enter => self.insert_str("\n"),
            KeyCode::Tab => self.insert_str("    "),
            KeyCode::Char(c) if !control && !command && !alt && !c.is_control() => {
                self.insert_str(&c.to_string())
            }
            _ => {}
        }
        self.preferred_column = None;
    }

    fn layout(&self, width: usize) -> EditorLayout {
        let width = width.max(1);
        let mut rows = vec![vec![(0, 0)]];
        let mut column = 0;
        let mut wrapped = false;
        for (byte, glyph) in self.text().grapheme_indices(true) {
            if glyph == "\n" {
                if wrapped {
                    *rows.last_mut().unwrap() = vec![(byte + glyph.len(), 0)];
                } else {
                    rows.push(vec![(byte + glyph.len(), 0)]);
                }
                column = 0;
                wrapped = false;
                continue;
            }
            wrapped = false;
            let size = if glyph == "\t" {
                4 - column % 4
            } else {
                glyph.width()
            }
            .min(width);
            if column + size > width {
                rows.last_mut().unwrap().pop();
                rows.push(vec![(byte, 0)]);
                column = 0;
            }
            column += size;
            if column == width {
                wrapped = true;
                rows.push(vec![(byte + glyph.len(), 0)]);
                column = 0;
            } else {
                rows.last_mut().unwrap().push((byte + glyph.len(), column));
            }
        }
        EditorLayout { rows }
    }
    pub fn desired_height(&self, width: u16) -> u16 {
        self.layout(width.into()).rows.len().min(u16::MAX as usize) as u16
    }
    pub fn cursor_pos_with_state(&self, area: Rect, state: TextAreaState) -> Option<(u16, u16)> {
        if area.is_empty() {
            return None;
        }
        let (row, column) = self.layout(area.width.into()).cursor(self.cursor());
        let visible = row.checked_sub(state.scroll)?;
        (visible < area.height as usize)
            .then_some((area.x + column as u16, area.y + visible as u16))
    }
    pub fn render(&self, area: Rect, buf: &mut Buffer, state: &mut TextAreaState) {
        if area.is_empty() {
            return;
        }
        self.width.set(area.width.into());
        let layout = self.layout(area.width.into());
        let (cursor_row, _) = layout.cursor(self.cursor());
        state.scroll = state
            .scroll
            .min(cursor_row)
            .max(cursor_row.saturating_sub(area.height as usize - 1));
        let selection = self.selection();
        let theme = Theme::current();
        for (row, positions) in layout
            .rows
            .iter()
            .enumerate()
            .skip(state.scroll)
            .take(area.height.into())
        {
            for &(byte, column) in positions {
                let Some(glyph) = self.text()[byte..]
                    .graphemes(true)
                    .next()
                    .filter(|g| *g != "\n")
                else {
                    continue;
                };
                let style = if selection.contains(&byte) {
                    theme.primary().bg(theme.bg_visual)
                } else {
                    theme.primary()
                };
                let tab = " ".repeat(4 - column % 4);
                let glyph = if glyph == "\t" {
                    &tab
                } else if glyph.width() > area.width as usize {
                    "�"
                } else {
                    glyph
                };
                buf.set_stringn(
                    area.x + column as u16,
                    area.y + (row - state.scroll) as u16,
                    glyph,
                    area.width as usize - column,
                    style,
                );
            }
        }
    }
}

struct EditorLayout {
    rows: Vec<Vec<(usize, usize)>>,
}
impl EditorLayout {
    fn cursor(&self, position: usize) -> (usize, usize) {
        self.rows
            .iter()
            .enumerate()
            .rev()
            .find_map(|(row, cells)| {
                cells
                    .iter()
                    .find(|(byte, _)| *byte == position)
                    .map(|(_, x)| (row, *x))
            })
            .unwrap_or((0, 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(editor: &mut TextArea, code: KeyCode, modifiers: KeyModifiers) {
        editor.input(KeyEvent::new(code, modifiers));
    }

    #[test]
    fn grapheme_selection_replacement_and_undo_keep_byte_boundaries() {
        let mut editor = TextArea::new();
        editor.insert_str("中👨‍👩‍👧‍👦e\u{301}");
        press(&mut editor, KeyCode::Left, KeyModifiers::SHIFT);
        press(&mut editor, KeyCode::Left, KeyModifiers::SHIFT);
        editor.insert_str("🦀");
        assert_eq!(editor.text(), "中🦀");
        assert!(editor.undo());
        assert_eq!(editor.text(), "中👨‍👩‍👧‍👦e\u{301}");
        press(
            &mut editor,
            KeyCode::Char('z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_eq!(editor.text(), "中🦀");
        press(&mut editor, KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(editor.text(), "中");
        editor.clear_history();
        assert!(!editor.undo());
    }

    #[test]
    fn wrapped_lines_do_not_add_a_second_newline_at_the_boundary() {
        let mut editor = TextArea::new();
        editor.set_text("abcd\n中e\u{301}");
        assert_eq!(editor.desired_height(4), 2);
        let area = Rect::new(2, 3, 4, 2);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 10));
        let mut state = TextAreaState::default();
        editor.render(area, &mut buffer, &mut state);
        assert_eq!(editor.cursor_pos_with_state(area, state), Some((5, 4)));
        press(&mut editor, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(editor.cursor(), 3);
        press(&mut editor, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(editor.cursor(), editor.text().len());
    }

    #[test]
    fn cursor_stays_visible_through_resizes_and_navigation() {
        let mut editor = TextArea::new();
        editor.set_text(&"中🦀a\n".repeat(8));
        let mut state = TextAreaState::default();
        for width in [1, 2, 7, 40, 3] {
            let area = Rect::new(0, 0, width, 3);
            let mut buffer = Buffer::empty(area);
            editor.render(area, &mut buffer, &mut state);
            assert!(area.contains(editor.cursor_pos_with_state(area, state).unwrap().into()));
            press(&mut editor, KeyCode::Home, KeyModifiers::CONTROL);
            editor.render(area, &mut buffer, &mut state);
            assert_eq!(editor.cursor_pos_with_state(area, state), Some((0, 0)));
            press(&mut editor, KeyCode::End, KeyModifiers::CONTROL);
        }
    }

    #[test]
    fn paste_normalizes_line_endings_and_release_events_do_not_edit() {
        let mut editor = TextArea::new();
        editor.insert_str("中文\r\nsecond");
        assert_eq!(editor.text(), "中文\nsecond");
        editor.input(KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(editor.text(), "中文\nsecond");
        press(&mut editor, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(editor.text(), "中文\n");
        press(&mut editor, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(editor.text(), "中文\nsecond");
    }
}
