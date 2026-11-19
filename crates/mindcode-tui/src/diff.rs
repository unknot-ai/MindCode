use crate::presentation::{
    text::{self, Row},
    theme::Theme,
};
use crate::state::DiffPreview;
use ratatui::text::{Line, Span};
use similar::{ChangeTag, TextDiff};

struct ChangeLine {
    text: String,
    lo: usize,
    ln: usize,
    tag: ChangeTag,
}

fn diff_hunks_from_strings(old: &str, new: &str, first: usize) -> Vec<Vec<ChangeLine>> {
    let diff = TextDiff::configure()
        .timeout(std::time::Duration::from_millis(500))
        .diff_lines(old, new);
    diff.grouped_ops(3)
        .into_iter()
        .map(|operations| {
            let mut old_line = operations[0].old_range().start + first;
            let mut new_line = operations[0].new_range().start + first;
            operations
                .iter()
                .flat_map(|operation| diff.iter_changes(operation))
                .map(|change| {
                    let line = ChangeLine {
                        text: change.to_string(),
                        lo: old_line,
                        ln: new_line,
                        tag: change.tag(),
                    };
                    old_line += usize::from(change.tag() != ChangeTag::Insert);
                    new_line += usize::from(change.tag() != ChangeTag::Delete);
                    line
                })
                .collect()
        })
        .collect()
}

pub(crate) struct RenderedRow {
    pub text: Row,
    /// Visual indentation before a wrapped continuation, not source text.
    pub copy_padding: u16,
}

impl From<Row> for RenderedRow {
    fn from(text: Row) -> Self {
        Self {
            text,
            copy_padding: 0,
        }
    }
}

pub(crate) fn rows(
    preview: &DiffPreview,
    qualifier: &str,
    show_path: bool,
    width: usize,
) -> Vec<Row> {
    rows_with_copy(preview, qualifier, show_path, width)
        .into_iter()
        .map(|row| row.text)
        .collect()
}

pub(crate) fn rows_with_copy(
    preview: &DiffPreview,
    qualifier: &str,
    show_path: bool,
    width: usize,
) -> Vec<RenderedRow> {
    let width = width.max(1);
    let theme = Theme::current();
    let hunks = if preview.truncated {
        Vec::new()
    } else {
        diff_hunks_from_strings(&preview.old, &preview.new, 1)
    };
    let added = hunks
        .iter()
        .flatten()
        .filter(|line| line.tag == ChangeTag::Insert)
        .count();
    let removed = hunks
        .iter()
        .flatten()
        .filter(|line| line.tag == ChangeTag::Delete)
        .count();
    let mut groups = Vec::new();
    if show_path && !preview.path.is_empty() {
        groups.push((
            Line::styled(preview.path.clone(), theme.fg(theme.text_secondary)),
            "",
        ));
    }
    if !preview.truncated {
        groups.push((
            Line::from(vec![
                Span::styled(format!("+{added}"), theme.fg(theme.diff_insert_fg)),
                Span::styled(format!(" −{removed}"), theme.fg(theme.diff_delete_fg)),
            ]),
            "  ",
        ));
    }
    for detail in [
        qualifier,
        if preview.relative_lines {
            "relative lines"
        } else {
            ""
        },
    ] {
        if !detail.is_empty() {
            groups.push((Line::styled(detail.to_owned(), theme.muted()), " · "));
        }
    }
    let mut rows = Vec::new();
    let mut header = Line::default();
    for (group, separator) in groups {
        if !header.spans.is_empty() {
            if header.width() + separator.chars().count() + group.width() > width {
                rows.extend(
                    text::wrap_rows(vec![std::mem::take(&mut header)], width)
                        .into_iter()
                        .map(RenderedRow::from),
                );
            } else {
                header.spans.push(Span::styled(separator, theme.muted()));
            }
        }
        header.spans.extend(group.spans);
    }
    if !header.spans.is_empty() {
        rows.extend(
            text::wrap_rows(vec![header], width)
                .into_iter()
                .map(RenderedRow::from),
        );
    }
    if preview.truncated {
        rows.extend(
            text::plain_rows(
                "Diff too long; preview omitted",
                width,
                theme.fg(theme.warning),
            )
            .into_iter()
            .map(RenderedRow::from),
        );
        return rows;
    }
    if hunks.is_empty() {
        rows.extend(
            text::plain_rows("No text changes", width, theme.muted())
                .into_iter()
                .map(RenderedRow::from),
        );
        return rows;
    }
    let digits = hunks
        .iter()
        .flatten()
        .map(|line| line.lo.max(line.ln))
        .max()
        .unwrap_or(1)
        .to_string()
        .len();
    let mut source = 0;
    for (index, hunk) in hunks.into_iter().enumerate() {
        if index > 0 {
            rows.extend(
                text::plain_rows("⋯", width, theme.muted())
                    .into_iter()
                    .map(RenderedRow::from),
            );
        }
        for line in hunk {
            let (old, new, sign, style) = match line.tag {
                ChangeTag::Equal => (
                    line.lo.to_string(),
                    line.ln.to_string(),
                    ' ',
                    theme.fg(theme.diff_equal_fg),
                ),
                ChangeTag::Delete => (
                    line.lo.to_string(),
                    String::new(),
                    '-',
                    theme.fg(theme.diff_delete_fg).bg(theme.diff_delete_bg),
                ),
                ChangeTag::Insert => (
                    String::new(),
                    line.ln.to_string(),
                    '+',
                    theme.fg(theme.diff_insert_fg).bg(theme.diff_insert_bg),
                ),
            };
            let gutter = if width > digits * 2 + 4 {
                format!("{old:>digits$} {new:>digits$} {sign} ")
            } else if width > digits + 3 {
                let number = if line.tag == ChangeTag::Delete {
                    old
                } else {
                    new
                };
                format!("{number:>digits$} {sign} ")
            } else if width > 2 {
                format!("{sign} ")
            } else {
                String::new()
            };
            let gutter_width = gutter.len();
            for mut row in text::plain_rows(
                line.text.trim_end_matches('\n'),
                width.saturating_sub(gutter_width),
                style,
            ) {
                row.line.spans.insert(
                    0,
                    Span::styled(
                        if row.continued {
                            " ".repeat(gutter_width)
                        } else {
                            gutter.clone()
                        },
                        theme.fg(theme.diff_gutter_fg),
                    ),
                );
                row.source = source;
                rows.push(RenderedRow {
                    copy_padding: if row.continued {
                        gutter_width as u16
                    } else {
                        0
                    },
                    text: row,
                });
            }
            source += 1;
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{content_diffs, input_diff};
    use agent_client_protocol as acp;

    fn preview(old: &str, new: &str) -> DiffPreview {
        input_diff(Some(&serde_json::json!({
            "path":"src/main.rs", "old_text":old, "new_text":new,
        })))
        .unwrap()
    }

    fn screen(rows: &[Row]) -> String {
        rows.iter()
            .map(|row| row.line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn changes_keep_old_and_new_line_numbers_and_count_logical_lines() {
        let diff = preview("head\nold\ntail\n", "head\nnew\nextra\ntail\n");
        let text = screen(&rows(&diff, "Proposed", false, 80));
        assert!(
            text.starts_with("+2 −1 · Proposed · relative lines"),
            "{text}"
        );
        assert!(text.contains("2   - old"), "{text}");
        assert!(text.contains("  2 + new"), "{text}");
        assert!(text.contains("3 4   tail"), "{text}");
        assert!(!text.contains("src/main.rs"));
    }

    #[test]
    fn narrow_headers_wrap_metadata_as_complete_phrases() {
        let diff = preview("before\n", "after\nextra\n");
        let text = screen(&rows(&diff, "Proposed", false, 30));
        assert!(
            text.starts_with("+2 −1 · Proposed\nrelative lines\n"),
            "{text}"
        );
        let mut long_path = diff;
        long_path.path = "src/long_directory/long_module/main.rs".into();
        let rendered = rows(&long_path, "Proposed", true, 30);
        assert!(rendered.iter().all(|row| row.line.width() <= 30));
        assert!(screen(&rendered).contains("relative lines\n"));
    }

    #[test]
    fn unicode_wrapping_keeps_background_and_continuations_within_the_viewport() {
        let value = "一段很长的中文内容 🦀 e\u{301} followed by source code";
        let diff = preview("", &format!("{value}\n"));
        for width in [1, 2, 8, 20, 36] {
            let rendered = rows(&diff, "", false, width);
            assert!(rendered.iter().all(|row| row.line.width() <= width));
            let changed: Vec<_> = rendered
                .iter()
                .filter(|row| row.line.style.bg == Some(Theme::current().diff_insert_bg))
                .collect();
            assert!(changed.len() > 1);
            assert!(!changed[0].continued);
            assert!(changed.iter().skip(1).all(|row| row.continued));
            if width >= 8 {
                let restored: String = changed
                    .iter()
                    .flat_map(|row| row.line.spans.iter().skip(1))
                    .map(|span| span.content.as_ref())
                    .collect();
                assert_eq!(restored, value);
            }
        }
    }

    #[test]
    fn file_diffs_and_request_snippets_keep_distinct_line_number_scopes() {
        let snippet = preview("before\n", "after\n");
        assert!(snippet.relative_lines);
        let full = content_diffs(&[acp::ToolCallContent::Diff(
            acp::Diff::new("src/main.rs", "after\n").old_text("before\n"),
        )])
        .pop()
        .unwrap();
        assert!(!full.relative_lines);
        let text = screen(&rows(&full, "Unconfirmed", true, 80));
        assert!(text.contains("src/main.rs") && text.contains("Unconfirmed"));
        assert!(!text.contains("relative"));
    }

    #[test]
    fn omitted_and_unchanged_previews_are_not_reported_as_edits() {
        let mut diff = preview("same\n", "same\n");
        assert!(screen(&rows(&diff, "", false, 40)).contains("No text changes"));
        diff.truncated = true;
        let text = screen(&rows(&diff, "Proposed", false, 40));
        assert!(text.contains("preview omitted"));
        assert!(!text.contains("+0") && !text.contains("−0"));
        let deletion = screen(&rows(&preview("old\n", ""), "Not applied", false, 80));
        assert!(deletion.contains("+0 −1 · Not applied"));
    }
}
