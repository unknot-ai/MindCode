use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Row {
    pub line: Line<'static>,
    pub source: usize,
    pub continued: bool,
}

pub(crate) fn truncate(value: &str, width: usize) -> String {
    if value.width() <= width {
        return value.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut budget = width - 1;
    let mut result = String::new();
    for glyph in value.graphemes(true) {
        let Some(remaining) = budget.checked_sub(glyph.width()) else {
            break;
        };
        result.push_str(glyph);
        budget = remaining;
    }
    result.push('…');
    result
}

pub(crate) fn wrap_rows(lines: Vec<Line<'static>>, width: usize) -> Vec<Row> {
    let limit = width.max(1);
    let mut rows = Vec::new();
    for (source, line) in lines.into_iter().enumerate() {
        let first = rows.len();
        rows.push(Row {
            line: Line::default().style(line.style),
            source,
            continued: false,
        });
        let mut used = 0;
        for span in line.spans {
            for glyph in span.content.graphemes(true) {
                let newline = glyph == "\n";
                if newline || (used > 0 && used + glyph.width() > limit) {
                    rows.push(Row {
                        line: Line::default().style(line.style),
                        source,
                        continued: !newline,
                    });
                    used = 0;
                }
                if newline {
                    continue;
                }
                let visible = if glyph.width() > limit { "�" } else { glyph };
                let current = &mut rows.last_mut().unwrap().line.spans;
                if let Some(last) = current.last_mut().filter(|s| s.style == span.style) {
                    last.content.to_mut().push_str(visible);
                } else {
                    current.push(Span::styled(visible.to_owned(), span.style));
                }
                used += visible.width();
            }
        }
        debug_assert!(rows.len() > first);
    }
    rows
}

pub(crate) fn plain_rows(value: &str, width: usize, style: Style) -> Vec<Row> {
    wrap_rows(
        value
            .split('\n')
            .map(|s| Line::styled(s.to_owned(), style))
            .collect(),
        width,
    )
}

pub(crate) fn plain(value: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    plain_rows(value, width, style)
        .into_iter()
        .map(|row| row.line)
        .collect()
}

pub(crate) fn markdown_rows(value: &str, width: usize) -> Vec<Row> {
    super::markdown::render(value, width)
}

#[cfg(test)]
pub(crate) fn markdown(value: &str, width: usize) -> Vec<Line<'static>> {
    markdown_rows(value, width)
        .into_iter()
        .map(|row| row.line)
        .collect()
}
