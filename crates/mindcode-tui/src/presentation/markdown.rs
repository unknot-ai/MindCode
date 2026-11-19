use super::{
    text::{self, Row},
    theme::Theme,
};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::sync::OnceLock;
use syntect::{easy::HighlightLines, highlighting::ThemeSet, parsing::SyntaxSet};
use unicode_width::UnicodeWidthStr;

struct Renderer<'a> {
    source: &'a str,
    starts: Vec<usize>,
    width: usize,
    rows: Vec<Row>,
    line: Line<'static>,
    styles: Vec<Style>,
    block_line: usize,
    lists: Vec<Option<u64>>,
    quote_depth: usize,
    table: Option<Table>,
}

struct Table {
    rows: Vec<Vec<Line<'static>>>,
    source: usize,
}

pub(super) fn render(source: &str, width: usize) -> Vec<Row> {
    let mut starts = vec![0];
    starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    let mut view = Renderer {
        source,
        starts,
        width: width.max(1),
        rows: Vec::new(),
        line: Line::default(),
        styles: vec![Theme::current().primary()],
        block_line: 0,
        lists: Vec::new(),
        quote_depth: 0,
        table: None,
    };
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let mut events = Parser::new_ext(source, options)
        .into_offset_iter()
        .peekable();
    while let Some((event, range)) = events.next() {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                view.finish_line();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    _ => String::new(),
                };
                let mut code = Vec::new();
                let mut block_end = range.end;
                for (event, range) in events.by_ref() {
                    match event {
                        Event::End(TagEnd::CodeBlock) => {
                            block_end = range.end;
                            break;
                        }
                        Event::Text(value) => code.push((value.into_string(), range.start)),
                        _ => {}
                    }
                }
                view.code(&language, code);
                let source = view.end_line(block_end);
                if let Some(blank) = view.rows.last_mut().filter(|row| row.line.spans.is_empty()) {
                    blank.source = source;
                }
            }
            Event::Start(Tag::Table(_)) => {
                view.finish_line();
                view.table = Some(Table {
                    rows: Vec::new(),
                    source: view.end_line(range.end),
                });
            }
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                view.table.as_mut().unwrap().rows.push(Vec::new());
            }
            Event::End(TagEnd::TableCell) => {
                view.table
                    .as_mut()
                    .unwrap()
                    .rows
                    .last_mut()
                    .unwrap()
                    .push(std::mem::take(&mut view.line));
            }
            Event::End(TagEnd::Table) => view.finish_table(),
            Event::Start(Tag::Paragraph | Tag::Heading { .. }) => {
                view.block_line = view.end_line(range.end);
                if matches!(event, Event::Start(Tag::Heading { .. })) {
                    view.styles.push(
                        Theme::current()
                            .fg(Theme::current().accent_assistant)
                            .add_modifier(Modifier::BOLD),
                    );
                }
                view.prefix();
            }
            Event::End(TagEnd::Paragraph | TagEnd::Heading(_)) => {
                view.finish_line();
                if matches!(event, Event::End(TagEnd::Heading(_))) {
                    view.styles.pop();
                }
                view.blank();
            }
            Event::Start(Tag::List(number)) => {
                view.finish_line();
                view.lists.push(number);
            }
            Event::End(TagEnd::List(_)) => {
                view.finish_line();
                view.lists.pop();
            }
            Event::Start(Tag::Item) => {
                view.finish_line();
                view.block_line = view.end_line(range.end);
                view.prefix();
                let indent = "  ".repeat(view.lists.len().saturating_sub(1));
                let marker = match view.lists.last_mut() {
                    Some(Some(number)) => {
                        let label = format!("{number}. ");
                        *number += 1;
                        label
                    }
                    _ => "• ".into(),
                };
                view.push(format!("{indent}{marker}"), Theme::current().muted());
            }
            Event::End(TagEnd::Item) => view.finish_line(),
            Event::Start(Tag::BlockQuote(_)) => {
                view.quote_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                view.finish_line();
                view.quote_depth = view.quote_depth.saturating_sub(1);
            }
            Event::Start(Tag::Strong | Tag::Emphasis | Tag::Strikethrough | Tag::Link { .. }) => {
                let style = view.style();
                let style = match event {
                    Event::Start(Tag::Strong) => style.add_modifier(Modifier::BOLD),
                    Event::Start(Tag::Emphasis) => style.add_modifier(Modifier::ITALIC),
                    Event::Start(Tag::Strikethrough) => style.add_modifier(Modifier::CROSSED_OUT),
                    _ => style
                        .fg(Theme::current().accent_assistant)
                        .add_modifier(Modifier::UNDERLINED),
                };
                view.styles.push(style);
            }
            Event::End(
                TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link,
            ) => {
                view.styles.pop();
            }
            Event::Text(value) | Event::Html(value) | Event::InlineHtml(value) => {
                view.push(value.into_string(), view.style())
            }
            Event::Code(value) => view.push(
                value.into_string(),
                Theme::current().fg(Theme::current().md_code),
            ),
            Event::InlineMath(value) | Event::DisplayMath(value) => {
                view.block_line = view.block_line.max(view.end_line(range.end));
                view.push(
                    value.into_string(),
                    view.style().add_modifier(Modifier::ITALIC),
                );
            }
            Event::SoftBreak | Event::HardBreak => view.finish_line(),
            Event::TaskListMarker(checked) => {
                view.push(if checked { "☑ " } else { "☐ " }.into(), view.style())
            }
            Event::Rule => {
                view.finish_line();
                view.block_line = view.end_line(range.end);
                view.push("─".repeat(view.width.min(24)), Theme::current().muted());
                view.finish_line();
            }
            _ => {}
        }
    }
    view.finish_line();
    while view
        .rows
        .last()
        .is_some_and(|row| row.line.spans.is_empty())
    {
        view.rows.pop();
    }
    view.rows
}

impl Renderer<'_> {
    fn end_line(&self, end: usize) -> usize {
        let last = self.source[..end]
            .trim_end_matches('\n')
            .len()
            .saturating_sub(1);
        self.starts
            .partition_point(|start| *start <= last)
            .saturating_sub(1)
    }
    fn line_at(&self, offset: usize) -> usize {
        self.starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1)
    }
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }
    fn push(&mut self, value: String, style: Style) {
        self.line.spans.push(Span::styled(value, style));
    }
    fn prefix(&mut self) {
        if self.line.spans.is_empty() && self.quote_depth > 0 {
            self.push("│ ".repeat(self.quote_depth), Theme::current().muted());
        }
    }
    fn append(&mut self, line: Line<'static>, source: usize) {
        self.rows.extend(
            text::wrap_rows(vec![line], self.width)
                .into_iter()
                .map(|row| Row { source, ..row }),
        );
    }
    fn finish_line(&mut self) {
        if self.line.spans.is_empty() || self.table.is_some() {
            return;
        }
        let line = std::mem::take(&mut self.line);
        self.append(line, self.block_line);
    }
    fn blank(&mut self) {
        if self.table.is_none()
            && self
                .rows
                .last()
                .is_some_and(|row| !row.line.spans.is_empty())
        {
            self.rows.push(Row {
                line: Line::default(),
                source: self.block_line,
                continued: false,
            });
        }
    }
    fn code(&mut self, language: &str, chunks: Vec<(String, usize)>) {
        static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
        static THEMES: OnceLock<ThemeSet> = OnceLock::new();
        let syntaxes = SYNTAXES.get_or_init(SyntaxSet::load_defaults_newlines);
        let themes = THEMES.get_or_init(ThemeSet::load_defaults);
        let syntax = syntaxes
            .find_syntax_by_token(language)
            .unwrap_or_else(|| syntaxes.find_syntax_plain_text());
        let mut highlighter = HighlightLines::new(syntax, &themes.themes["base16-ocean.dark"]);
        let style = Theme::current().primary().bg(Theme::current().md_code_bg);
        for (chunk, offset) in chunks {
            let mut byte = offset;
            for value in chunk.split_inclusive('\n') {
                let spans = highlighter
                    .highlight_line(value, syntaxes)
                    .map(|tokens| {
                        tokens
                            .into_iter()
                            .map(|(highlight, text)| {
                                let color = highlight.foreground;
                                Span::styled(
                                    text.trim_end_matches('\n').replace('\t', "    "),
                                    Style::default().fg(Color::Rgb(color.r, color.g, color.b)),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_else(|_| vec![Span::raw(value.trim_end_matches('\n').to_owned())]);
                let source = self.line_at(byte);
                self.append(Line::from(spans).style(style), source);
                self.block_line = source;
                byte += value.len();
            }
        }
        self.blank();
    }
    fn finish_table(&mut self) {
        let table = self.table.take().unwrap();
        let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        let available = self.width.saturating_sub(columns.saturating_sub(1) * 3);
        let mut widths = vec![1; columns];
        for cells in &table.rows {
            for (index, cell) in cells.iter().enumerate() {
                widths[index] = widths[index].max(cell.width()).min(self.width);
            }
        }
        while widths.iter().sum::<usize>() > available.max(columns) {
            let (index, size) = widths
                .iter()
                .enumerate()
                .max_by_key(|(_, size)| **size)
                .unwrap();
            if *size <= 1 {
                break;
            }
            widths[index] -= 1;
        }
        for (row_index, cells) in table.rows.iter().enumerate() {
            let wrapped: Vec<_> = (0..columns)
                .map(|index| {
                    text::wrap_rows(
                        vec![cells.get(index).cloned().unwrap_or_default()],
                        widths[index],
                    )
                })
                .collect();
            let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
            for row in 0..height {
                let mut line = Line::default();
                for index in 0..columns {
                    if index > 0 {
                        line.spans
                            .push(Span::styled(" │ ", Theme::current().muted()));
                    }
                    let cell = wrapped[index]
                        .get(row)
                        .map(|row| row.line.clone())
                        .unwrap_or_default();
                    let padding = widths[index].saturating_sub(cell.to_string().width());
                    line.spans.extend(cell.spans);
                    line.spans.push(Span::raw(" ".repeat(padding)));
                }
                self.append(line, table.source);
            }
            if row_index == 0 {
                let rule = widths
                    .iter()
                    .map(|width| "─".repeat(*width))
                    .collect::<Vec<_>>()
                    .join("─┼─");
                self.append(Line::styled(rule, Theme::current().muted()), table.source);
            }
        }
        self.block_line = table.source;
        self.blank();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_styles_tasks_quotes_and_links_remain_readable() {
        let rows = render(
            "> **bold *inside*** [link](https://example.org)\n\n- [x] 完成\n- [ ] 待办\n\n$E=mc^2$",
            60,
        );
        let shown = rows
            .iter()
            .map(|row| row.line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("bold inside link"), "{shown}");
        assert!(shown.contains("☑ 完成") && shown.contains("☐ 待办"));
        assert!(shown.contains("E=mc^2"));
        assert!(rows.iter().flat_map(|row| &row.line.spans).any(|span| span
            .content
            .contains("inside")
            && span
                .style
                .add_modifier
                .contains(Modifier::BOLD | Modifier::ITALIC)));
    }

    #[test]
    fn highlighted_code_and_wrapped_table_retain_original_source_lines() {
        let value = "```rust\nlet x = 3;\n```\n\n| 中文 | emoji |\n|---|---|\n| 测试 | 👨‍👩‍👧‍👦 |";
        for width in [1, 2, 8, 24, 80] {
            let rows = render(value, width);
            assert!(rows.iter().all(|row| row.line.width() <= width));
            assert!(rows.iter().all(|row| row.source < value.lines().count()));
            assert!(rows.iter().any(|row| row.source == 1));
            assert!(rows.iter().any(|row| row.source == 6));
        }
        let rows = render(value, 80);
        let code = rows
            .iter()
            .find(|row| row.line.to_string().contains("let x"))
            .unwrap();
        assert!(
            code.line
                .spans
                .iter()
                .filter_map(|span| span.style.fg)
                .collect::<std::collections::HashSet<_>>()
                .len()
                > 1
        );
    }
}
