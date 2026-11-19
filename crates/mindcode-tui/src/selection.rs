//! Mouse selection in the transcript and the text a release copies.

use crate::state::{App, Entry};
use crossterm::event::{MouseEvent, MouseEventKind};
use ratatui::text::Line;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Cells every entry row spends on its marker before the text.
pub(crate) const PREFIX: u16 = 4;
/// Ticks between scroll steps while a drag rests at an edge.
const SCROLL_EVERY: u8 = 3;

/// What a rendered transcript row shows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RowMeta {
    /// Entry the row belongs to; queued messages count on from the entries.
    pub entry: usize,
    /// Carries text after the prefix; padding and separators do not.
    pub text: bool,
    /// Wrapped continuation of the row above.
    pub continued: bool,
    /// Visual padding before a continuation that must not enter copied text.
    pub copy_padding: u16,
    /// Line of a reply's Markdown; a block's rows all carry its last line.
    pub source: Option<usize>,
}

/// A rendered row and a cell of the transcript in it.
pub(crate) type Point = (usize, u16);

#[derive(Debug)]
pub(crate) struct Selection {
    pub anchor: Point,
    pub head: Point,
    pub dragging: bool,
    /// Where the drag last reported the mouse, as column and row of the screen.
    pointer: Option<(u16, u16)>,
    /// Ticks since the drag last scrolled.
    rest: u8,
}

impl App {
    /// The selected rows and cells in reading order, both ends included;
    /// nothing until a drag has left the cell it started in.
    pub fn selection_span(&self) -> Option<(Point, Point)> {
        let selection = self.selection.as_ref()?;
        (selection.anchor != selection.head).then(|| {
            (
                selection.anchor.min(selection.head),
                selection.anchor.max(selection.head),
            )
        })
    }

    fn transcript_unreachable(&self) -> bool {
        self.active_popup().is_some() || self.transcript_area.is_empty() || self.rendered.is_empty()
    }

    /// The nearest point of the visible transcript.
    fn point(&self, column: u16, row: u16) -> Point {
        let area = self.transcript_area;
        let row = row.clamp(area.y, area.bottom() - 1) - area.y;
        (
            (self.scroll + row as usize).min(self.rendered.len() - 1),
            column.clamp(area.x, area.right() - 1) - area.x,
        )
    }

    pub(crate) fn select_with(&mut self, mouse: MouseEvent) {
        if self.transcript_unreachable() {
            self.selection = self.selection.take().filter(|s| !s.dragging);
            return;
        }
        match mouse.kind {
            MouseEventKind::Down(_) => {
                // The margins beside the transcript start a selection at its nearest cell.
                let area = self.transcript_area;
                self.selection = (area.y..area.bottom()).contains(&mouse.row).then(|| {
                    let point = self.point(mouse.column, mouse.row);
                    Selection {
                        anchor: point,
                        head: point,
                        dragging: true,
                        pointer: None,
                        rest: 0,
                    }
                });
            }
            MouseEventKind::Drag(_) => {
                let head = self.point(mouse.column, mouse.row);
                let Some(selection) = self.selection.as_mut().filter(|s| s.dragging) else {
                    return;
                };
                selection.head = head;
                selection.pointer = Some((mouse.column, mouse.row));
                if selection.head != selection.anchor {
                    // Text must not move under the mouse while it is being picked.
                    self.follow = false;
                }
            }
            _ => {
                let Some(selection) = self.selection.as_mut().filter(|s| s.dragging) else {
                    return;
                };
                selection.dragging = false;
                match self.selection_text() {
                    Some(text) => self.copy_request = Some(text),
                    None => self.selection = None,
                }
                if self.scroll == self.rendered.len().saturating_sub(self.viewport_height) {
                    self.follow = true;
                    self.unread = false;
                }
            }
        }
    }

    /// Scrolls on while a drag rests at the top or bottom of the transcript:
    /// the terminal reports the mouse only when it moves.
    pub(crate) fn tick(&mut self) {
        if self.transcript_unreachable() {
            return;
        }
        let area = self.transcript_area;
        let Some(selection) = self.selection.as_mut().filter(|s| s.dragging) else {
            return;
        };
        let Some((column, row)) = selection.pointer else {
            return;
        };
        let (down, distance) = if row <= area.y {
            (false, area.y - row)
        } else if row + 1 >= area.bottom() {
            (true, row + 1 - area.bottom())
        } else {
            selection.rest = 0;
            return;
        };
        selection.rest += 1;
        if selection.rest < SCROLL_EVERY {
            return;
        }
        selection.rest = 0;
        let step = match distance {
            0..=1 => 1,
            2..=4 => 2,
            _ => 4,
        };
        let max = self.rendered.len().saturating_sub(self.viewport_height);
        self.scroll = if down {
            (self.scroll + step).min(max)
        } else {
            self.scroll.saturating_sub(step)
        };
        self.follow = false;
        let head = self.point(column, row);
        if let Some(selection) = self.selection.as_mut() {
            selection.head = head;
        }
    }

    /// What a release copies. Inside one wrapped line it is the picked cells.
    /// Across lines a reply gives the lines of its Markdown source, and other
    /// entries the text they show.
    pub(crate) fn selection_text(&self) -> Option<String> {
        let (start, end) = self.selection_span()?;
        let meta = &self.rendered_meta;
        let last = end.0.min(self.rendered.len().checked_sub(1)?);
        let one_line = (start.0 + 1..=last).all(|row| meta[row].continued);
        let mut parts = Vec::new();
        let mut row = start.0;
        while row <= last {
            let entry = meta[row].entry;
            let rows = row..(row..=last)
                .find(|row| meta[*row].entry != entry)
                .unwrap_or(last + 1);
            row = rows.end;
            parts.extend(match self.entries.get(entry) {
                Some(Entry::Assistant(body)) if !one_line => self.source(body, rows),
                _ => self.shown(rows, start, end),
            });
        }
        let text = parts.join("\n");
        (!text.trim().is_empty()).then_some(text)
    }

    /// The text `rows` show between the two ends of the selection, wrapped
    /// rows joined back into their line.
    fn shown(&self, rows: Range<usize>, start: Point, end: Point) -> Option<String> {
        let mut text = String::new();
        let mut any = false;
        for row in rows {
            let meta = self.rendered_meta[row];
            if !meta.text {
                continue;
            }
            if any && !meta.continued {
                text.truncate(text.trim_end_matches(' ').len());
                text.push('\n');
            }
            any = true;
            let from = if row == start.0 { start.1 } else { 0 };
            let to = if row == end.0 { end.1 } else { u16::MAX };
            text.push_str(
                &cells(
                    &self.rendered[row],
                    from.max(PREFIX.saturating_add(meta.copy_padding)),
                    to,
                )
                .0,
            );
        }
        text.truncate(text.trim_end_matches(' ').len());
        any.then_some(text)
    }

    /// The lines of a reply's Markdown behind `rows`. A row carries the last
    /// line of its block, so the first block starts after the row above it.
    fn source(&self, body: &str, rows: Range<usize>) -> Option<String> {
        let meta = &self.rendered_meta;
        let mut top = rows.clone().find(|row| meta[*row].source.is_some())?;
        let first = meta[top].source?;
        while top > 0 && meta[top - 1].source == Some(first) {
            top -= 1;
        }
        let above = top.checked_sub(1).and_then(|row| meta[row].source);
        let from = above.map_or(0, |line| line + 1).min(first);
        let lines: Vec<&str> = body.split('\n').collect();
        let mut to = rows
            .filter_map(|row| meta[row].source)
            .max()?
            .min(lines.len() - 1);
        // A code block picked through its last line keeps its closing fence.
        let fence = |line: &str| {
            let line = line.trim_start();
            line.starts_with("```") || line.starts_with("~~~")
        };
        if lines[..=to].iter().filter(|line| fence(line)).count() % 2 == 1
            && lines.get(to + 1).is_some_and(|line| fence(line))
        {
            to += 1;
        }
        let text = lines[from.min(to)..=to].join("\n");
        let text = text.trim_matches('\n');
        (!text.is_empty()).then(|| text.to_owned())
    }
}

/// The text in cells `from..=to` of a row and the cells it covers; a glyph
/// that straddles an end is taken whole.
pub(crate) fn cells(line: &Line<'_>, from: u16, to: u16) -> (String, Range<u16>) {
    let mut text = String::new();
    let mut covered = from..from;
    let mut column = 0;
    for grapheme in line
        .spans
        .iter()
        .flat_map(|span| span.content.graphemes(true))
    {
        let end = column + grapheme.width() as u16;
        if column <= to && end > from {
            if text.is_empty() {
                covered.start = column;
            }
            covered.end = end;
            text.push_str(grapheme);
        }
        column = end;
    }
    (text, covered)
}
